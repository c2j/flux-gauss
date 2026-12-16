fn infer_select_result_type(var_type: &str, sql: &str) -> String {
    if matches!(var_type, "Integer" | "Long" | "int" | "long" | "Double" | "Float" | "BigDecimal") && sql.contains("||")
    {
        "String".to_string()
    } else {
        var_type.to_string()
    }
}

use crate::context::StatementContext;
use crate::expr::is_nullish_java_expr;
use crate::types::{ConversionError, DmlStatement, DmlType, ProcedureInfo, ServiceCall, UnresolvedCall};
use regex::Regex;

static ELEM_LIST_TYPE_RE: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"(?i)java\.util\.List<(.+)>").unwrap());
use std::collections::HashMap;
use std::sync::OnceLock;

fn ident_string(id: &ogsql_parser::Ident) -> String {
    id.as_str().to_string()
}

fn out_param_set_expr(var_java: &str, method_id: &str, args: &str, proc: &ProcedureInfo) -> String {
    let base_name = if var_java.contains('.') { var_java.split('.').next().unwrap() } else { var_java };
    // var_java is camelCase (e.g. "pFinalBal") but proc.parameters[].name is snake_case (e.g. "p_final_bal")
    // so match by normalizing both to a comparable form
    let param_type = proc
        .parameters
        .iter()
        .find(|p| p.is_out() && (p.name == base_name || snake_to_camel(&p.name) == base_name))
        .map(|p| p.java_type.as_str())
        .unwrap_or("Object");
    let mapper_call = format!("mapper.{}({})", method_id, args);
    // Issue #192: a zero-row mapper result is null — String.valueOf(null)
    // would store the literal "null" and new BigDecimal("null") would throw
    // NumberFormatException. Route through a temp and preserve NULL.
    if param_type == "Object" || param_type == "String" {
        format!(
            "{{ Object _outVal = {}; {}.set(_outVal == null ? null : String.valueOf(_outVal)); }}",
            mapper_call, var_java
        )
    } else if param_type.contains("BigDecimal") {
        format!(
            "{{ Object _outVal = {}; {}.set(_outVal == null ? null : new java.math.BigDecimal(String.valueOf(_outVal))); }}",
            mapper_call, var_java
        )
    } else {
        format!("{}.set(({}) {});", var_java, param_type, mapper_call)
    }
}
use crate::naming::{java_method_name, package_to_classname, snake_to_camel, snake_to_pascal};
use crate::type_map::{java_type_to_jdbc, sql_type_to_jdbc};

fn cast_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\s*::\s*(?:VARCHAR2|NVARCHAR2)\b").unwrap())
}

fn strip_sql_comments(sql: &str) -> String {
    let re = Regex::new(r"--[^\n]*").unwrap();
    re.replace_all(sql, "").to_string()
}

fn into_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\s+into\s+\w+(\s*\.\s*\w+)*(\s*,\s*\w+(\s*\.\s*\w+)*)*").unwrap())
}

fn capture_into_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bINTO\s+(\w+(?:\s*,\s*\w+)*)").unwrap())
}

fn is_terminal_statement(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("return ")
        || trimmed.starts_with("return;")
        || trimmed.starts_with("throw ")
        || trimmed.starts_with("break;")
        || trimmed.starts_with("break ")
        || trimmed.starts_with("continue;")
        || trimmed.starts_with("continue ")
}

pub(crate) fn is_unreachable_after_terminal(java_logic_lines: &[String]) -> bool {
    let mut depth: i32 = 0;
    // if/else 双分支均终止 → 后续语句不可达（PL/SQL 允许，JLS 不允许）。
    // 反向扫描时跟踪：每个分支【最后一条】语句是否终止（深度 1 处首个
    // 非结构行）、是否跨过 else 边界、各分支终止标志。
    let mut pending_term: Option<bool> = None;
    let mut branch_terms: Vec<bool> = Vec::new();
    let mut saw_else = false;
    for line in java_logic_lines.iter().rev() {
        let t = line.trim_start();
        if t.starts_with("//") || t.is_empty() {
            continue;
        }
        // 屏障：扫描回到 else 分支【内部】（depth==0，尚未跨过其收尾 `}`）时，
        // 分支前的代码不影响分支内可达性 → 直接判可达（旧行为，承重）。
        // depth==1 的 `} else {` 则是"刚闭合的 if/else"的分支边界，走下方跟踪。
        if depth == 0 && t.starts_with("} else") {
            return false;
        }
        // else 边界（`} else {` / `} else if (`）：仅最内层（depth==1）生效，
        // 嵌套分支的 else 不污染外层跟踪。`else {` 独立行暂不支持（与旧行为一致）。
        if depth == 1 && t.starts_with('}') && t.contains("else") {
            branch_terms.push(pending_term.take().unwrap_or(false));
            saw_else = true;
        }
        let opens = t.chars().filter(|&c| c == '{').count() as i32;
        let closes = t.chars().filter(|&c| c == '}').count() as i32;
        depth += closes - opens; // reverse: } opens scope, { closes it
                                 // 深度 1 的【首个】非结构行 = 该分支的最后一条语句（反向即末语句）。
        if depth == 1 && pending_term.is_none() && opens == 0 && closes == 0 {
            pending_term = Some(is_terminal_statement(t));
        }
        if depth <= 0 {
            // if/else（含 else-if 链）所有分支均终止 → 其后语句不可达。
            if saw_else
                && pending_term == Some(true)
                && !branch_terms.is_empty()
                && branch_terms.iter().all(|b| *b)
                && t.contains("if")
                && t.contains('(')
            {
                return true;
            }
            // 结构关闭，重置跟踪器（避免泄漏到外层作用域）。
            pending_term = None;
            branch_terms.clear();
            saw_else = false;
            if t.starts_with("return") || t.starts_with("throw") || t.starts_with("currentState = ") {
                return true;
            }
            if t.starts_with("break") {
                return false;
            }
            if depth < 0 {
                break; // exited current block — unreachability doesn't cross blocks
            }
        }
    }
    false
}

/// Emit EXCEPTION WHEN handlers as Java catch clauses.
///
/// A single named handler keeps the legacy `catch (BusinessException e)`
/// shape. Two or more named handlers cannot each emit that catch — javac
/// rejects duplicate catches of the same type — so they share ONE catch
/// dispatching on the condition name (`BusinessException.plName`, set by
/// named `RAISE`; falls back to `getMessage()` for legacy
/// `throw new BusinessException("name")`). Unmatched named exceptions
/// rethrow; `WHEN OTHERS` handlers merge into a trailing
/// `catch (Exception)`. A terminal handler body no longer truncates the
/// remaining handlers.
pub(crate) fn emit_exception_handlers<F>(
    proc: &mut ProcedureInfo,
    handlers: &[ogsql_parser::ast::plpgsql::PlExceptionHandler],
    mut process_stmt: F,
) -> Result<(), ConversionError>
where
    F: FnMut(&ogsql_parser::ast::plpgsql::PlStatement, &mut ProcedureInfo) -> Result<(), ConversionError>,
{
    use ogsql_parser::ast::plpgsql::PlExceptionHandler;
    let is_others = |h: &PlExceptionHandler| {
        h.conditions.is_empty() || h.conditions.iter().any(|c| c.eq_ignore_ascii_case("others"))
    };
    let named: Vec<&PlExceptionHandler> = handlers.iter().filter(|h| !is_others(h)).collect();
    let others: Vec<&PlExceptionHandler> = handlers.iter().filter(|h| is_others(h)).collect();
    let saved_catch_var = proc.current_catch_var.take();
    let dead_try = enclosing_try_is_dead(proc);

    let emit_scaffold = |proc: &mut ProcedureInfo, line: String| {
        if dead_try {
            proc.java_logic_lines.push(format!("// UNREACHABLE: {}", line));
        } else {
            proc.java_logic_lines.push(line);
        }
    };

    let emit_body = |proc: &mut ProcedureInfo,
                     evar: &str,
                     stmts: &[ogsql_parser::ast::plpgsql::PlStatement],
                     process_stmt: &mut F|
     -> Result<(), ConversionError> {
        emit_scaffold(proc, format!("    __SQLERRM__ = {evar}.getMessage();"));
        emit_scaffold(proc, "    __SQLCODE__ = -1;".into());
        proc.current_catch_var = Some(evar.to_string());
        for s in stmts {
            process_stmt(s, proc)?;
            // A terminal statement (return/throw/break/continue) makes the
            // rest of the handler unreachable — javac rejects dead code.
            if is_unreachable_after_terminal(&proc.java_logic_lines) {
                break;
            }
        }
        Ok(())
    };

    if named.len() == 1 {
        let h = named[0];
        let evar = next_catch_evar(proc);
        let cond = h.conditions.join(", ");
        emit_scaffold(proc, format!("}} catch (BusinessException {evar}) {{ // {}", cond));
        emit_body(proc, &evar, &h.statements, &mut process_stmt)?;
    } else if named.len() > 1 {
        let evar = next_catch_evar(proc);
        let cond = named.iter().map(|h| h.conditions.join(", ")).collect::<Vec<_>>().join("; ");
        emit_scaffold(proc, format!("}} catch (BusinessException {evar}) {{ // {}", cond));
        // Dispatch branches: each WHEN becomes an `else if` guarded by a
        // name match; unmatched named exceptions rethrow.
        for (i, h) in named.iter().enumerate() {
            let kw = if i == 0 { "if" } else { "else if" };
            let name_checks: Vec<String> = h
                .conditions
                .iter()
                .map(|c| {
                    let c = c.replace('\\', "\\\\").replace('"', "\\\"");
                    format!(
                        "\"{}\".equalsIgnoreCase({}.getPlName()) || \"{}\".equalsIgnoreCase({}.getMessage())",
                        c, evar, c, evar
                    )
                })
                .collect();
            emit_scaffold(proc, format!("    {} ({}) {{", kw, name_checks.join(" || ")));
            emit_body(proc, &evar, &h.statements, &mut process_stmt)?;
            emit_scaffold(proc, "    }".into());
        }
        if others.is_empty() {
            emit_scaffold(proc, format!("    else {{ throw {evar}; }}"));
        } else {
            // PL semantics: a named exception matching no WHEN falls through
            // to WHEN OTHERS — emit the OTHERS bodies in the else branch
            // (the trailing catch (Exception) still covers non-Business
            // throwables).
            emit_scaffold(proc, "    else {".into());
            for h in &others {
                emit_body(proc, &evar, &h.statements, &mut process_stmt)?;
            }
            emit_scaffold(proc, "    }".into());
        }
    }
    if !others.is_empty() {
        let evar = next_catch_evar(proc);
        emit_scaffold(proc, format!("}} catch (Exception {evar}) {{"));
        for h in &others {
            emit_body(proc, &evar, &h.statements, &mut process_stmt)?;
        }
    }

    proc.current_catch_var = saved_catch_var;
    Ok(())
}

fn next_catch_evar(proc: &mut ProcedureInfo) -> String {
    let n = proc.catch_counter;
    proc.catch_counter += 1;
    format!("__e{}", n + 1)
}

/// True when the `try {` owning the catch clauses about to be emitted was
/// itself dead-code-marked (`// UNREACHABLE:`) — e.g. code after an
/// unconditional RETURN. Catch scaffolding must be commented in lockstep or
/// javac sees an orphan `catch` with no `try`.
fn enclosing_try_is_dead(proc: &ProcedureInfo) -> bool {
    let mut depth: i32 = 0;
    for line in proc.java_logic_lines.iter().rev() {
        let raw = line.trim_start();
        let commented = raw.starts_with("// UNREACHABLE:");
        let t = raw.strip_prefix("// UNREACHABLE:").unwrap_or(raw).trim_start();
        if depth == 0 && t.starts_with("try") && t.contains('{') {
            return commented;
        }
        let opens = t.chars().filter(|&c| c == '{').count() as i32;
        let closes = t.chars().filter(|&c| c == '}').count() as i32;
        depth += closes - opens;
        if depth < 0 {
            break;
        }
    }
    false
}

fn resolve_var_type<'a>(proc: &'a ProcedureInfo, var_name: &str) -> (&'a str, bool) {
    if let Some(t) = proc.local_vars.get(&var_name.to_lowercase()) {
        return (t.as_str(), false);
    }
    for p in &proc.parameters {
        if p.name == var_name {
            return (p.java_type.as_str(), p.is_out());
        }
    }
    ("Object", false)
}

/// Issue #192: Java primitive types cannot hold NULL — SELECT INTO /
/// FETCH targets declared as primitives keep the legacy skip-on-null
/// behavior instead of emitting `= null` (which would not compile).
fn is_primitive_java_type(t: &str) -> bool {
    matches!(t, "int" | "long" | "double" | "float" | "short" | "byte" | "boolean" | "char")
}

fn row_extraction_expr(row_var: &str, col_name: &str, declared_type: &str) -> (String, bool) {
    // Issue #192: row-map extraction routes through the null-preserving
    // `_toX` helpers — a SQL NULL / missing column must yield Java null,
    // not BigDecimal.ZERO / 0L / 0.
    match declared_type {
        // Boxed numerics route through the null-preserving `_toX` helpers;
        // primitive targets cannot hold null and keep the legacy
        // null→zero-literal extraction (unboxing `_toX` null would NPE).
        "Long" => (format!("_toLong({}.get(\"{}\"))", row_var, col_name), false),
        "long" => (format!("({}.get(\"{}\") instanceof Number ? ((Number) {}.get(\"{}\")).longValue() : 0L)", row_var, col_name, row_var, col_name), false),
        "Integer" => (format!("_toInteger({}.get(\"{}\"))", row_var, col_name), false),
        "int" => (format!("({}.get(\"{}\") instanceof Number ? ((Number) {}.get(\"{}\")).intValue() : 0)", row_var, col_name, row_var, col_name), false),
        "String" => (format!("({}.get(\"{}\") instanceof String ? (String) {}.get(\"{}\") : {}.get(\"{}\") != null ? String.valueOf({}.get(\"{}\")) : null)", row_var, col_name, row_var, col_name, row_var, col_name, row_var, col_name), false),
        t if t.contains("BigDecimal") => (format!("_toBigDecimal({}.get(\"{}\"))", row_var, col_name), false),
        "Double" => (format!("_toDouble({}.get(\"{}\"))", row_var, col_name), false),
        "double" | "float" => (format!("({}.get(\"{}\") instanceof Number ? ((Number) {}.get(\"{}\")).doubleValue() : 0.0)", row_var, col_name, row_var, col_name), false),
        "Float" => (format!("_toFloat({}.get(\"{}\"))", row_var, col_name), false),
        t if t.contains("Timestamp") => (format!("({}.get(\"{}\") instanceof java.sql.Timestamp ? (java.sql.Timestamp) {}.get(\"{}\") : null)", row_var, col_name, row_var, col_name), false),
        t if t.contains("java.sql.Date") => (format!("({}.get(\"{}\") instanceof java.sql.Date ? (java.sql.Date) {}.get(\"{}\") : null)", row_var, col_name, row_var, col_name), false),
        t if t.contains("List<") || t.contains("ArrayList") => (format!("(java.util.List) {}.get(\"{}\")", row_var, col_name), false),
        t if t.contains("Map<String") => (format!("(Map<String, Object>) {}.get(\"{}\")", row_var, col_name), false),
        t if t.contains("AtomicReference") && t.contains("Integer") => (format!(".set(_toInteger({}.get(\"{}\")))", row_var, col_name), true),
        t if t.contains("AtomicReference") && t.contains("Long") => (format!(".set(_toLong({}.get(\"{}\")))", row_var, col_name), true),
        t if t.contains("AtomicReference") && t.contains("BigDecimal") => (format!(".set(_toBigDecimal({}.get(\"{}\")))", row_var, col_name), true),
        t if t.contains("AtomicReference") && t.contains("String") => (format!(".set({}.get(\"{}\") instanceof String ? (String) {}.get(\"{}\") : {}.get(\"{}\") != null ? String.valueOf({}.get(\"{}\")) : null)", row_var, col_name, row_var, col_name, row_var, col_name, row_var, col_name), true),
        "Boolean" => (format!("({}.get(\"{}\") instanceof Boolean ? (Boolean) {}.get(\"{}\") : null)", row_var, col_name, row_var, col_name), false),
        "boolean" => (format!("Boolean.TRUE.equals({}.get(\"{}\"))", row_var, col_name), false),
        "Object" => (String::new(), false),
        _ => (format!("{}.get(\"{}\")", row_var, col_name), false),
    }
}

fn is_control_structure_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with('}')
        || t.starts_with("if ")
        || t.starts_with("if(")
        || t.starts_with("} else")
        || t.starts_with("else ")
        || t.starts_with("else{")
        || t.starts_with("while ")
        || t.starts_with("while(")
        || t.starts_with("for ")
        || t.starts_with("for(")
        || t.starts_with("try")
        || t.starts_with("catch")
        || t.starts_with("switch ")
        || t.starts_with("switch(")
}

fn preprocess_cursor_sql(sql: &str, using_args: &[ogsql_parser::ast::Expr], proc: &ProcedureInfo) -> String {
    let mut result = sql.to_string();

    let positional_re = regex::Regex::new(r":\s*(\d+)").unwrap();
    if !positional_re.is_match(&result) {
        return result;
    }

    let arg_names: Vec<String> = if !using_args.is_empty() {
        using_args
            .iter()
            .map(|a| match a {
                ogsql_parser::ast::Expr::ColumnRef(name) | ogsql_parser::ast::Expr::PlVariable(name)
                    if name.len() == 1 =>
                {
                    ident_string(&name[0])
                }
                _ => crate::expr::expr_to_java(a, proc),
            })
            .collect()
    } else {
        proc.parameters.iter().filter(|p| !p.is_out()).map(|p| p.name.clone()).collect()
    };

    if arg_names.is_empty() {
        return result;
    }

    // Strip USING clause BEFORE positional param replacement, so byte offsets stay valid
    if let Some(using_pos) = result.to_lowercase().rfind(" using ") {
        result = result[..using_pos].to_string();
    }

    result = positional_re
        .replace_all(&result, |caps: &regex::Captures| {
            let idx: usize = caps[1].parse().unwrap_or(1);
            if idx >= 1 && idx <= arg_names.len() {
                let java_name = crate::naming::snake_to_camel(&arg_names[idx - 1]);
                format!("#{{{}}}", java_name)
            } else {
                format!(":{}", idx)
            }
        })
        .to_string();

    result
}

/// Would the first `}` of a new structural line match a `{` that sits in
/// already-commented (dead) code? Scans backwards over structural braces —
/// processed in reverse order per line so `} else {` contributes its `{`
/// (the else-branch opener) before its `}` (the if-branch closer).
fn closing_brace_matches_dead_code(lines: &[String]) -> bool {
    let mut pending = 1i32; // one unmatched `}` supplied by the new line
    for line in lines.iter().rev() {
        let trimmed = line.trim_start();
        // `// UNREACHABLE:`-prefixed lines still carry live structure — their
        // braces must participate in matching. Plain `//` comments do not.
        let code = if let Some(rest) = trimmed.strip_prefix("// UNREACHABLE:") {
            rest.trim_start()
        } else if trimmed.starts_with("//") {
            continue;
        } else {
            trimmed
        };
        let mut braces = crate::generate::service::structural_braces(code);
        braces.reverse();
        for c in braces {
            match c {
                '}' => pending += 1,
                '{' => {
                    pending -= 1;
                    if pending == 0 {
                        return trimmed.starts_with("//");
                    }
                }
                _ => {}
            }
        }
    }
    false
}

fn push_logic_line(proc: &mut ProcedureInfo, line: String) {
    let _trimmed_line = line.trim_start();
    if is_control_structure_line(&line) {
        // Closing braces must stay paired with their opener: a `}`-led line
        // is only suppressed when its matching `{` was itself commented out
        // (otherwise `} catch`/`}` would be orphaned — javac error).
        if is_unreachable_after_terminal(&proc.java_logic_lines) {
            let dead = if _trimmed_line.starts_with('}') {
                closing_brace_matches_dead_code(&proc.java_logic_lines)
            } else {
                true
            };
            if dead {
                proc.java_logic_lines.push(format!("// UNREACHABLE: {}", line));
            } else {
                proc.java_logic_lines.push(line);
            }
        } else {
            proc.java_logic_lines.push(line);
        }
        return;
    }
    // switch 的 case/default 标签不受前序不可达影响——注释掉标签会破坏 switch。
    let is_case_label = {
        let s = line.trim_start();
        s.starts_with("case ") || s.starts_with("default")
    };
    if is_unreachable_after_terminal(&proc.java_logic_lines) {
        let is_for_query_setup = line.starts_with("List<Map<String, Object>>") && line.contains("List = mapper.select");
        let is_null_guard = line.starts_with("if (") && line.contains("List == null)");
        let is_for_loop = line.starts_with("for (Map<String, Object>");
        if is_for_query_setup || is_null_guard || is_for_loop || is_case_label {
            proc.java_logic_lines.push(line);
            return;
        }
        proc.java_logic_lines.push(format!("// UNREACHABLE: {}", line));
        return;
    }
    // If the previous line was already marked UNREACHABLE, this line is also unreachable
    if let Some(last) = proc.java_logic_lines.last() {
        if last.trim_start().starts_with("// UNREACHABLE:") && !is_case_label {
            proc.java_logic_lines.push(format!("// UNREACHABLE: {}", line));
            return;
        }
    }
    // Defensive: if this return follows another return at the same scope level
    // (handles edge cases where is_unreachable_after_terminal may miss)
    if _trimmed_line.starts_with("return ") || _trimmed_line == "return;" {
        let mut depth: i32 = 0;
        for prev in proc.java_logic_lines.iter().rev() {
            let pt = prev.trim_start();
            if pt.starts_with("//") || pt.is_empty() {
                continue;
            }
            depth += pt.chars().filter(|&c| c == '}').count() as i32;
            depth -= pt.chars().filter(|&c| c == '{').count() as i32;
            if depth < 0 {
                break;
            }
            if depth == 0 {
                if pt.starts_with("return") || pt.starts_with("throw") {
                    proc.java_logic_lines.push(format!("// UNREACHABLE: {}", line));
                    return;
                }
                break;
            }
        }
    }
    proc.java_logic_lines.push(line);
}

fn strip_out_param_get(java: &str, proc: &ProcedureInfo) -> String {
    if let Some(base) = java.strip_suffix(".get()") {
        let camel = crate::naming::snake_to_camel;
        for p in &proc.parameters {
            if p.is_out() && camel(&p.name) == base {
                return base.to_string();
            }
        }
    }
    java.to_string()
}

fn dml_method_name(dml_type: &str, proc_name: &str, ctx: &mut StatementContext, semantic_key: Option<&str>) -> String {
    let candidate = {
        let counter = &mut ctx.dml_counter;
        if let Some(sk) = semantic_key {
            let key = format!("{}_{}", dml_type, sk);
            let n = counter.entry(key).or_insert(0);
            let suffix = if *n > 0 { format!("_{}", n) } else { String::new() };
            *n += 1;
            format!("{}{}{}", dml_type, snake_to_pascal(sk), suffix)
        } else {
            let key = format!("{}_{}", dml_type, proc_name);
            let n = counter.entry(key).or_insert(0);
            let suffix = if *n > 0 { format!("_{}", n) } else { String::new() };
            *n += 1;
            format!("{}{}{}", dml_type, snake_to_pascal(proc_name), suffix)
        }
    };
    // The per-key counters above cannot see collisions ACROSS keys: a
    // semantic-keyed `select{Table}` and a proc-name-keyed `select{Proc}`
    // can render the same method_id when Pascal(table) == Pascal(proc)
    // (issue #128 — two overloads shared one `<select id>` whose XML only
    // bound the first parameter set → BindingException at runtime).
    // `dml_used_ids` is the package-wide guard: first free `_N` suffix wins.
    if !ctx.dml_used_ids.contains(&candidate) {
        ctx.dml_used_ids.insert(candidate.clone());
        return candidate;
    }
    let stem = match candidate.rsplit_once('_') {
        Some((s, n)) if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) => s.to_string(),
        _ => candidate.clone(),
    };
    let mut n = 1usize;
    loop {
        let alt = format!("{}_{}", stem, n);
        if !ctx.dml_used_ids.contains(&alt) {
            ctx.dml_used_ids.insert(alt.clone());
            return alt;
        }
        n += 1;
    }
}

fn extract_dml_target_table(stmt: &ogsql_parser::ast::Statement) -> Option<String> {
    use ogsql_parser::ast::Statement;

    match stmt {
        Statement::Select(s) => extract_first_table_name(&s.node.from),
        Statement::Insert(s) => s.node.table.last().map(ident_string),
        Statement::Update(s) => extract_first_table_name(&s.node.tables),
        Statement::Delete(s) => extract_first_table_name(&s.node.tables),
        Statement::Merge(s) => extract_first_table_name(std::slice::from_ref(&s.node.target)),
        _ => None,
    }
}

fn extract_first_table_name(tables: &[ogsql_parser::ast::TableRef]) -> Option<String> {
    use ogsql_parser::ast::TableRef;
    tables.first().and_then(|t| match t {
        TableRef::Table { name, .. } => name.last().map(ident_string),
        _ => None,
    })
}

fn build_mapper_call_args(proc: &ProcedureInfo) -> String {
    let mut parts: Vec<String> = Vec::new();
    for p in &proc.parameters {
        if p.is_out() {
            continue;
        }
        let jn = snake_to_camel(&p.name);
        parts.push(jn);
    }
    parts.join(", ")
}

fn detect_dml_type(sql: &str) -> Option<DmlType> {
    let upper = sql.trim_start().to_uppercase();
    if upper.starts_with("SELECT") {
        Some(DmlType::Select)
    } else if upper.starts_with("INSERT") {
        Some(DmlType::Insert)
    } else if upper.starts_with("UPDATE") {
        Some(DmlType::Update)
    } else if upper.starts_with("DELETE") {
        Some(DmlType::Delete)
    } else if ["TRUNCATE", "ALTER", "DROP", "CREATE", "MERGE"].iter().any(|v| upper.starts_with(v)) {
        // Issue #145 B5b/B5c (Python `_detect_sql_type` 对偶): 非查询写动词
        // 归 Update 走 <update> 标签——此前落入 None→Select 默认分支，
        // 产出非法的 <select> TRUNCATE，MERGE 则被整句注释掉。
        Some(DmlType::Update)
    } else {
        None
    }
}

fn select_capture_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^select\s+(.+)$").unwrap())
}

/// Parse a bare PL/SQL expression by wrapping it in `SELECT ...` and pulling
/// the first projection back out. Used for the `:= v` fragment that
/// ogsql-parser splits off a `coll(i) := v` assignment (review #129 P1-3).
fn parse_select_expr(rhs: &str) -> Option<ogsql_parser::ast::Expr> {
    use ogsql_parser::ast::{SelectTarget, Statement};
    let (stmts, errors) = ogsql_parser::Parser::parse_sql(&format!("SELECT {}", rhs));
    if !errors.is_empty() {
        return None;
    }
    let stmt = stmts.into_iter().next()?;
    if let Statement::Select(sel) = stmt.statement {
        if let Some(SelectTarget::Expr(expr, _)) = sel.node.targets.into_iter().next() {
            return Some(expr);
        }
    }
    None
}

fn try_parse_inline_var_decl(sql: &str, _proc: &ProcedureInfo) -> Option<(String, String, Option<String>)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(
        r"(?i)^(\w+)\s+(number|numeric|integer|int|bigint|varchar2?|text|decimal|date|timestamp|boolean)\s*(?:\([^)]*\))?\s*(?::=\s*(.+?))?\s*;?\s*$"
    ).unwrap());
    let caps = re.captures(sql)?;
    let var_name = caps.get(1)?.as_str().to_string();
    let sql_type = caps.get(2)?.as_str();
    let default_expr = caps.get(3).map(|m| {
        let d = m.as_str().trim();
        if d.starts_with('\'') && d.ends_with('\'') {
            format!("\"{}\"", &d[1..d.len() - 1])
        } else if d.parse::<i64>().is_ok() || d.parse::<f64>().is_ok() {
            d.to_string()
        } else {
            crate::naming::snake_to_camel(d)
        }
    });
    let java_type =
        crate::type_map::sql_type_to_java(sql_type).map(|s| s.to_string()).unwrap_or_else(|| "Object".to_string());
    Some((var_name, java_type, default_expr))
}

fn clean_sql_for_mapper(sql: &str, dml_type: DmlType) -> String {
    let mut s = sql.to_string();
    if matches!(dml_type, DmlType::Select) {
        let sql_lower = s.to_lowercase();
        // Use simple string search instead of regex for "into" keyword
        let into_pos = {
            let mut pos = None;
            let mut search_start = 0;
            while let Some(found) = sql_lower[search_start..].find("into") {
                let abs_pos = search_start + found;
                // Word boundary check: char before "into" must not be alphanumeric
                if abs_pos > 0 && sql_lower.as_bytes()[abs_pos - 1].is_ascii_alphanumeric() {
                    search_start = abs_pos + 4;
                    continue;
                }
                let after = &sql_lower[abs_pos + 4..];
                if after.trim_start().starts_with("values") {
                    search_start = abs_pos + 4;
                    continue;
                }
                pos = Some(abs_pos);
                break;
            }
            pos
        };

        if let Some(ipos) = into_pos {
            if let Some(from_pos) = sql_lower[ipos..].find("from").map(|p| ipos + p) {
                let into_text = s[ipos + 4..from_pos].trim();
                let before_into = &s[..ipos];
                let from_and_rest = &s[from_pos..];

                let into_fields: Vec<&str> = into_text
                    .split(',')
                    .map(|f| f.trim())
                    .map(|f| {
                        let dot_pos = f.find('.');
                        if let Some(dp) = dot_pos {
                            f[dp + 1..].trim()
                        } else {
                            f.trim()
                        }
                    })
                    .collect();

                if let Some(sel_caps) = select_capture_regex().captures(before_into) {
                    let select_list = sel_caps.get(1).unwrap().as_str();
                    let columns: Vec<&str> = select_list.split(',').map(|c| c.trim()).collect();

                    let into_raw_fields: Vec<&str> = into_text.split(',').map(|f| f.trim()).collect();
                    let has_record_field = into_raw_fields.iter().any(|f| f.contains('.'));

                    if columns.len() == 1 && into_fields.len() == 1 && !has_record_field {
                        s = format!("select {} {}", select_list, from_and_rest);
                        return s;
                    }

                    if columns.len() == into_fields.len() {
                        let needs_alias = columns.iter().zip(into_fields.iter()).any(|(c, f)| c != f);
                        if needs_alias {
                            let aliased: Vec<String> = columns
                                .iter()
                                .zip(into_fields.iter())
                                .map(
                                    |(col, field)| {
                                        if col == field {
                                            col.to_string()
                                        } else {
                                            format!("{} AS {}", col, field)
                                        }
                                    },
                                )
                                .collect();
                            s = format!("select {} {}", aliased.join(" , "), from_and_rest);
                            return s;
                        }
                    }
                }
            }
        }

        s = into_regex().replace(&s, "").to_string();
    }
    s
}

fn extract_into_var_from_text(sql: &str) -> Option<String> {
    let re = regex::Regex::new(r"(?i)\bINTO\s+(\w+)").ok()?;
    let caps = re.captures(sql)?;
    let var_name = caps.get(1)?.as_str().to_string();
    let remaining = &sql[caps.get(0).unwrap().end()..];
    let re2 = regex::Regex::new(r"(?i)^\s*,\s*\w+").ok()?;
    if re2.is_match(remaining) {
        return None;
    }
    Some(var_name)
}

fn extract_into_var_count_from_text(sql: &str) -> usize {
    match capture_into_regex().captures(sql) {
        Some(caps) => caps.get(1).map(|m| m.as_str().split(',').count()).unwrap_or(0),
        None => 0,
    }
}

fn resolve_package_name(pkg_hint: &str, summaries: &HashMap<String, crate::types::PackageSummary>) -> Option<String> {
    if summaries.contains_key(pkg_hint) {
        return Some(pkg_hint.to_string());
    }
    for key in summaries.keys() {
        if key.to_lowercase() == pkg_hint.to_lowercase() {
            return Some(key.clone());
        }
    }
    None
}

fn extract_table_ref(table_ref: &ogsql_parser::ast::TableRef, proc: &mut ProcedureInfo) {
    use ogsql_parser::ast::TableRef;
    if let TableRef::Table { name, .. } = table_ref {
        let table_name = name.last().map(ident_string).unwrap_or_default();
        if !table_name.is_empty() {
            proc.table_refs.insert(table_name);
        }
    }
}

fn next_select_var_name(proc: &mut ProcedureInfo) -> String {
    proc.select_counter += 1;
    if proc.select_counter == 1 {
        "_row".to_string()
    } else {
        format!("_row{}", proc.select_counter)
    }
}

fn next_result_var_name(proc: &mut ProcedureInfo) -> String {
    proc.select_counter += 1;
    if proc.select_counter == 1 {
        "_result".to_string()
    } else {
        format!("_result{}", proc.select_counter)
    }
}

fn extract_var_name_from_expr(expr: &ogsql_parser::ast::Expr) -> Option<String> {
    match expr {
        ogsql_parser::ast::Expr::ColumnRef(name) | ogsql_parser::ast::Expr::PlVariable(name) if name.len() == 1 => {
            Some(ident_string(&name[0]))
        }
        _ => None,
    }
}

/// Convert a USING arg expression to a SQL literal if it's a built-in function.
/// Returns Some(sql_text) for known SQL functions, None otherwise.
fn expr_to_sql_literal(expr: &ogsql_parser::ast::Expr) -> Option<String> {
    use ogsql_parser::ast::Expr;
    match expr {
        Expr::ColumnRef(name) if name.len() == 1 => match name[0].to_lowercase().as_str() {
            "systimestamp" | "sysdate" | "current_timestamp" | "localtimestamp" => {
                Some("CURRENT_TIMESTAMP".to_string())
            }
            "current_user" | "user" => Some("CURRENT_USER".to_string()),
            "current_date" => Some("CURRENT_DATE".to_string()),
            "current_time" => Some("CURRENT_TIME".to_string()),
            _ => None,
        },
        Expr::FunctionCall { name, args, .. } if args.is_empty() => {
            let func_name = name.first()?;
            match func_name.to_lowercase().as_str() {
                "systimestamp" | "sysdate" | "current_timestamp" | "localtimestamp" => {
                    Some("CURRENT_TIMESTAMP".to_string())
                }
                "current_user" | "user" => Some("CURRENT_USER".to_string()),
                "current_date" => Some("CURRENT_DATE".to_string()),
                "current_time" => Some("CURRENT_TIME".to_string()),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Extract (parent_var, field_name) from dotted expressions like `v_result.emp_id`.
/// Returns None for non-dotted or unsupported expressions.
fn extract_dotted_ref_from_expr(expr: &ogsql_parser::ast::Expr) -> Option<(String, String)> {
    match expr {
        ogsql_parser::ast::Expr::ColumnRef(name) | ogsql_parser::ast::Expr::PlVariable(name) if name.len() == 2 => {
            Some((ident_string(&name[0]), ident_string(&name[1])))
        }
        _ => None,
    }
}

fn extract_assignment_target_name(target: &ogsql_parser::ast::Expr) -> Option<String> {
    use ogsql_parser::ast::Expr;
    match target {
        Expr::ColumnRef(name) | Expr::PlVariable(name) if name.len() == 1 => Some(ident_string(&name[0])),
        _ => None,
    }
}

/// `s.diff_column` 形态：root 是游标 FOR 循环记录变量或 Map 类型局部变量
/// （生成 Java 为 Map）。Python `_is_record_field_ref` 的对偶实现。
fn is_record_field_ref(root: &str, proc: &ProcedureInfo) -> bool {
    let root_lower = root.to_lowercase();
    if proc.loop_vars.contains(&root_lower) {
        return true;
    }
    proc.local_vars.get(&root_lower).is_some_and(|t| t.starts_with("Map<"))
}

/// 记录字段引用 → MyBatis 占位符名 `root_field`，并登记 Java 取值表达式
/// （`s.get("diff_column")`）。Issue #144 batch1b：动态 SQL 片段里的
/// `s.diff_column`（游标 FOR 记录字段）此前退化为裸 `diffColumn` 占位符，
/// 调用点生成不存在的局部变量实参。Python `_record_field_placeholder` 对偶。
fn record_field_placeholder(root: &str, field: &str, proc: &mut ProcedureInfo) -> String {
    let placeholder = format!("{}_{}", root, field);
    proc.dot_access_exprs.insert(placeholder.clone(), format!("{}.get(\"{}\")", snake_to_camel(root), field));
    proc.dot_access_roots.insert(placeholder.clone(), root.to_string());
    placeholder
}

/// Issue #144 batch5g (Python `_process_for` 记录循环变量 DML 展开对偶):
/// 记录型 FOR 循环（Query/Cursor，%ROWTYPE）体内产生的静态 DML 若引用
/// `r.field`，把字段访问改写为 `#{r_field}` 占位符并登记
/// `(r_field, "Object")` extra_param（占位符名 → `r.get("field")` 实参经
/// `record_field_placeholder`/`dot_access_exprs` 桥接）；整记录裸引用兜底
/// 登记 `(rJava, "Object")`（Map 实参 → Object 形参可编译）。
fn expand_record_loop_var_dmls(proc: &mut ProcedureInfo, variable: &str, var_java: &str, dml_start: usize) {
    let field_re = regex::Regex::new(&format!(r"(?:^|[^\w$#{{}}]){}\.(\w+)", regex::escape(variable))).unwrap();
    let ph_re = regex::Regex::new(r"[#\$]\{(\w+)").unwrap();
    let bare_re = regex::Regex::new(&format!(r"(?i)\b{}\b", regex::escape(variable))).unwrap();

    // Pass 1: 判定哪些 DML 引用循环变量并收集字段名（只读 sql_text）。
    let mut work: Vec<(usize, Vec<String>)> = Vec::new();
    for (i, dml) in proc.dml_statements.iter().enumerate().skip(dml_start) {
        let sql_raw = dml.sql_text.clone();
        if sql_raw.is_empty() {
            continue;
        }
        let uses = ph_re.captures_iter(&sql_raw).any(|c| c.get(1).is_some_and(|m| m.as_str() == var_java))
            || bare_re.is_match(&sql_raw);
        if !uses {
            continue;
        }
        let (masked, _) = crate::generate::mapper::mask_sql_literals(&sql_raw);
        let mut fields: Vec<String> = Vec::new();
        for caps in field_re.captures_iter(&masked) {
            let f = caps.get(1).unwrap().as_str().to_string();
            if !fields.contains(&f) {
                fields.push(f);
            }
        }
        work.push((i, fields));
    }

    // Pass 2: 登记占位符并改写 sql_text/base_sql（需要 &mut proc）。
    for (i, fields) in work {
        // 每个字段先登记 dot_access_exprs（record_field_placeholder 返回
        // `root_field`，与占位符名一致）。
        for f in &fields {
            record_field_placeholder(variable, f, proc);
        }
        let rewrite = |sql: &str| -> String {
            let (masked, spans) = crate::generate::mapper::mask_sql_literals(sql);
            let mut out = String::with_capacity(masked.len());
            let mut last = 0usize;
            for caps in field_re.captures_iter(&masked) {
                let m = caps.get(0).unwrap();
                let field = caps.get(1).unwrap().as_str();
                let whole = m.as_str();
                // 保留前导边界字符（非捕获组只保证不匹配，不进替换文本）。
                let prefix_len = whole.len() - variable.len() - 1 - field.len();
                out.push_str(&masked[last..m.start()]);
                out.push_str(&whole[..prefix_len]);
                out.push_str("#{");
                out.push_str(variable);
                out.push('_');
                out.push_str(field);
                out.push('}');
                last = m.end();
            }
            out.push_str(&masked[last..]);
            crate::generate::mapper::restore_sql_literals(&out, &spans)
        };
        let dml = &mut proc.dml_statements[i];
        let sql_raw = dml.sql_text.clone();
        dml.sql_text = rewrite(&sql_raw);
        if !dml.base_sql.is_empty() {
            let bs = dml.base_sql.clone();
            dml.base_sql = rewrite(&bs);
        }
        let mut seen: std::collections::HashSet<String> = dml.extra_params.iter().map(|(n, _)| n.clone()).collect();
        for f in fields {
            let ph = format!("{}_{}", variable, f);
            if seen.insert(ph.clone()) {
                dml.extra_params.push((ph, "Object".to_string()));
            }
        }
        // 整记录裸引用兜底（少见）：Map 实参 → Object 形参可编译。
        if bare_re.is_match(&dml.sql_text) && seen.insert(var_java.to_string()) {
            dml.extra_params.push((var_java.to_string(), "Object".to_string()));
        }
    }
}

/// 片段是否引用了循环记录字段占位符（`#{j_column_name}` ← `j.column_name`）。
/// Issue #144 batch2b：这类片段只在对应循环体内有效；concat-chain 合并把它
/// 拖进循环外的模板会在调用点生成循环变量越界引用。Python `_frag_refs_loop_record` 对偶。
fn frag_refs_loop_record(frag: &str, proc: &ProcedureInfo) -> bool {
    if proc.dot_access_roots.is_empty() {
        return false;
    }
    let placeholder_re = regex::Regex::new(r"[#\$]\{(\w+)").unwrap();
    for caps in placeholder_re.captures_iter(frag) {
        let ph = &caps[1];
        if let Some(root) = proc.dot_access_roots.get(ph) {
            if proc.loop_vars.contains(&root.to_lowercase()) {
                return true;
            }
        }
    }
    let dotted_re = regex::Regex::new(r"[#\$]\{(\w+)\.\w+").unwrap();
    for caps in dotted_re.captures_iter(frag) {
        if proc.loop_vars.contains(&caps[1].to_lowercase()) {
            return true;
        }
    }
    false
}

/// 把 SQL 文本（模板 + 动态条件片段）中出现的记录字段占位符补进
/// extra_params（类型 Object）。Python `_append_dot_access_params` 对偶 —
/// Rust 的 concat-chain 片段不合并进模板文本，因此除模板本身外还要扫描
/// dynamic_conditions 的 sql_fragment。
fn append_dot_access_params(proc: &ProcedureInfo, texts: &[&str], extra: &mut Vec<(String, String)>) {
    if proc.dot_access_exprs.is_empty() {
        return;
    }
    let placeholder_re = regex::Regex::new(r"[#\$]\{(\w+)").unwrap();
    let mut refs: std::collections::HashSet<String> = std::collections::HashSet::new();
    for text in texts {
        for caps in placeholder_re.captures_iter(text) {
            refs.insert(caps[1].to_string());
        }
    }
    let seen: std::collections::HashSet<String> = extra.iter().map(|(n, _)| n.clone()).collect();
    for ph in proc.dot_access_exprs.keys() {
        if refs.contains(ph) && !seen.contains(ph) {
            extra.push((ph.clone(), "Object".to_string()));
        }
    }
}

/// Flatten a BinaryOp(||) concatenation tree into a SQL template with placeholders.
/// Returns (sql_template, [(java_name, is_identifier), ...]) or None if the expression
/// is not a recognizable SQL concatenation pattern.
/// Issue #144 batch4d (Python `_is_bind_prefix` + `$k` emit 对偶):
/// `... = :' || <for-range-var>` 在动态 SQL 拼接里构造 `:1`、`:2`… 位置绑定
/// 文本，值由 EXECUTE USING 提供。命中时把前导 `:` 换成 `$k` 标记并返回
/// true（调用方不得再登记参数）；孤立的 `':'` 字面量（IN 子句构造器）不算。
fn try_emit_pos_bind(parts: &mut Vec<String>, proc: &mut ProcedureInfo, var_name: &str) -> bool {
    let prev = parts.last().map(|p| p.trim_end().to_string()).unwrap_or_default();
    if !(prev.ends_with(':') && !prev[..prev.len() - 1].trim().is_empty()) {
        return false;
    }
    if !proc.for_range_vars.contains(&var_name.to_lowercase()) {
        return false;
    }
    proc.concat_bind_seq += 1;
    let k = proc.concat_bind_seq;
    if let Some(p) = parts.last_mut() {
        let t = p.trim_end();
        *p = t[..t.len() - 1].to_string();
    }
    parts.push(format!("${}", k));
    true
}

fn flatten_concat(expr: &ogsql_parser::ast::Expr, proc: &mut ProcedureInfo) -> Option<(String, Vec<(String, bool)>)> {
    let mut parts: Vec<String> = Vec::new();
    let mut params: Vec<(String, bool)> = Vec::new();
    proc.concat_bind_seq = 0;
    flatten_concat_inner(expr, proc, &mut parts, &mut params);
    if parts.is_empty() {
        return None;
    }
    let sql_template = parts.join("");
    let first_word = sql_template.split_whitespace().next()?.to_lowercase();
    let sql_verbs = [
        "select",
        "insert",
        "update",
        "delete",
        "truncate",
        "alter",
        "drop",
        "create",
        "merge",
        "savepoint",
        "rollback",
    ];
    if !sql_verbs.contains(&first_word.as_str()) {
        return None;
    }
    Some((sql_template, params))
}

fn detect_sql_concat_append(
    target_name: &str,
    expression: &ogsql_parser::ast::Expr,
    proc: &mut ProcedureInfo,
) -> Option<(String, String, String)> {
    use ogsql_parser::ast::Expr;
    if let Expr::BinaryOp { left, op, .. } = expression {
        if op != "||" {
            return None;
        }
        let left_var = extract_leftmost_var_from_concat(left);
        if left_var != target_name {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        let mut _params: Vec<(String, bool)> = Vec::new();
        proc.concat_bind_seq = 0;
        flatten_suffix_after_var(expression, target_name, proc, &mut parts, &mut _params);
        if parts.is_empty() {
            return None;
        }
        let sql_fragment = parts.join("").trim().to_string();
        if sql_fragment.is_empty() {
            return None;
        }
        let clause_type = classify_clause_type(&sql_fragment);
        Some((target_name.to_string(), sql_fragment, clause_type))
    } else {
        None
    }
}

fn extract_leftmost_var_from_concat(expr: &ogsql_parser::ast::Expr) -> String {
    use ogsql_parser::ast::Expr;
    match expr {
        Expr::PlVariable(name) | Expr::ColumnRef(name) if !name.is_empty() => ident_string(&name[name.len() - 1]),
        Expr::BinaryOp { left, op, .. } if op == "||" => extract_leftmost_var_from_concat(left),
        _ => String::new(),
    }
}

fn flatten_suffix_after_var(
    expr: &ogsql_parser::ast::Expr,
    var_name: &str,
    proc: &mut ProcedureInfo,
    parts: &mut Vec<String>,
    params: &mut Vec<(String, bool)>,
) -> bool {
    use ogsql_parser::ast::Expr;
    if let Expr::BinaryOp { left, op, right } = expr {
        if op != "||" {
            return false;
        }
        match left.as_ref() {
            Expr::PlVariable(name) | Expr::ColumnRef(name) if !name.is_empty() && name[name.len() - 1] == var_name => {
                flatten_concat_inner(right, proc, parts, params);
                return true;
            }
            _ => {}
        }
        if flatten_suffix_after_var(left, var_name, proc, parts, params) {
            flatten_concat_inner(right, proc, parts, params);
            return true;
        }
    }
    false
}

fn classify_clause_type(sql_template: &str) -> String {
    let trimmed = sql_template.trim_start();
    let first_word = trimmed.split_whitespace().next().unwrap_or("").to_lowercase();
    match first_word.as_str() {
        "where" => "WHERE".to_string(),
        "order" => "ORDER_BY".to_string(),
        "set" => "SET".to_string(),
        "and" => "AND".to_string(),
        "or" => "OR".to_string(),
        "group" => "GROUP_BY".to_string(),
        "having" => "HAVING".to_string(),
        "limit" => "LIMIT".to_string(),
        "offset" => "OFFSET".to_string(),
        "for" => "FOR_UPDATE".to_string(),
        "join" | "inner" | "left" | "right" | "full" | "cross" => "JOIN".to_string(),
        _ => "OTHER".to_string(),
    }
}

/// Strip "IMMEDIATE" prefix from FOR-IN-EXECUTE query strings.
/// The ogsql-parser emits "IMMEDIATE v_sql" for `FOR rec IN EXECUTE IMMEDIATE v_sql`.
fn strip_execute_prefix(query: &str) -> &str {
    let trimmed = query.trim();
    let lower = trimmed.to_lowercase();
    if lower.starts_with("execute immediate ") {
        return trimmed["execute immediate ".len()..].trim_start();
    }
    if lower.starts_with("immediate ") {
        return trimmed["immediate ".len()..].trim_start();
    }
    trimmed
}

/// Check if a query string is a PL/pgSQL variable reference rather than actual SQL.
fn is_variable_reference(query: &str) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return false;
    }
    let upper = trimmed.to_uppercase();
    let sql_keywords = ["SELECT", "INSERT", "UPDATE", "DELETE", "WITH", "MERGE", "TRUNCATE", "EXECUTE", "IMMEDIATE"];
    for kw in &sql_keywords {
        if upper.starts_with(kw) {
            return false;
        }
    }
    !trimmed.contains(' ') && trimmed.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// Try to resolve the base SQL text for a dynamic SQL variable.
/// Checks `dynamic_sql_templates` for the variable name.
fn resolve_dynamic_sql_text(proc: &ProcedureInfo, var_name: &str) -> Option<String> {
    if let Some((sql_template, _concat_vars)) = proc.dynamic_sql_templates.get(var_name) {
        return Some(sql_template.clone());
    }
    None
}

/// Collect dynamic conditions from `sql_concat_chain` for a variable.
fn collect_dynamic_conditions(proc: &ProcedureInfo, var_name: &str) -> Vec<crate::types::DynamicCondition> {
    let mut conditions = Vec::new();
    if let Some(chain) = proc.sql_concat_chain.get(var_name) {
        for (condition_expr, sql_fragment, clause_type) in chain {
            conditions.push(crate::types::DynamicCondition {
                condition_expr: condition_expr.clone(),
                sql_fragment: sql_fragment.clone(),
                clause_type: clause_type.clone(),
                tag_name: String::new(),
            });
        }
    }
    conditions
}

/// Build extra_params from the dynamic SQL template's concat variables.
fn collect_extra_params_from_template(proc: &ProcedureInfo, var_name: &str) -> Vec<(String, String)> {
    let mut extra_params = Vec::new();
    if let Some((_, concat_vars)) = proc.dynamic_sql_templates.get(var_name) {
        for (java_name, _is_ident) in concat_vars {
            // Issue #155: expr_N 占位符若已登记 dot_access_exprs（等价 Java
            // 表达式）则必须进 extra_params，否则 XML 占位符无绑定。
            if java_name.starts_with("expr_") && !proc.dot_access_exprs.contains_key(java_name) {
                continue;
            }
            let (var_type, _) = resolve_var_type(proc, java_name);
            if !extra_params.iter().any(|(n, _)| n == java_name) {
                extra_params.push((java_name.clone(), var_type.to_string()));
            }
        }
    }
    extra_params
}

/// Issue #155 (Python `_is_identifier_context` 对偶): 判断 concat 当前落点是
/// SQL 标识符位置（表名/列名 → `${}` 原文替换）还是值位置（→ `#{}` 绑定）。
/// 尾部以 `'` 结尾表示处于字面量引号内 → 值位置；以 `=` 结尾同理；
/// 其余（空格、`from `/`update ` 等关键字尾）为标识符位置。
fn is_identifier_context(parts: &[String]) -> bool {
    let Some(last) = parts.last() else { return true };
    let trailing = last.trim_end();
    if trailing.ends_with('\'') {
        let mut inner = trailing;
        if inner.len() >= 2 && inner.starts_with('\'') {
            inner = &inner[1..];
        }
        if inner.ends_with('\'') {
            inner = &inner[..inner.len() - 1];
        }
        let inner_r = inner.trim_end();
        if inner_r.ends_with('.') {
            return true;
        }
        let tail_kw = inner_r.split_whitespace().last().unwrap_or("").to_lowercase();
        return matches!(tail_kw.as_str(), "update" | "from" | "join" | "into" | "table" | "truncate");
    }
    !trailing.ends_with('=')
}

/// Issue #155 r4: 字面量**内容**（不含外围引号）是否构成 SQL 片段——
/// 以子句关键字开头（`AND`/`WHERE`/`SELECT`…）、含比较/拼接操作符
/// （` = `/`<>`,`||`,`:=`,`::`）、绑定记号（`:name`/`${}`/`#{}`）或
/// `REPLACE(`/`IN (`/`LIKE`/`BETWEEN`/`IS NULL` 等构成。普通值
/// （`'X'`、`'t_issue155'`、`'A=B'` 无空格等号）返回 false。
fn looks_like_sql_fragment(content: &str) -> bool {
    static FRAG_RE: OnceLock<Regex> = OnceLock::new();
    let re = FRAG_RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\s*(?:and|or|where|select|insert|update|delete|set|order|group|having|limit|offset|union|minus|intersect|values|into|from|join|inner|left|right|full|cross|on|using|for|fetch)\b|\s=\s|[=(]\s*=|\|\||:=|::|:\s*[a-z_]\w*|\$\{|#\{|\breplace\s*\(|\bin\s*\(|\blike\b|\bbetween\b|\bis\s+(?:not\s+)?null\b",
        )
        .unwrap()
    });
    re.is_match(content)
}

/// `sql_expr_vars` 已存内容是否为 SQL 片段——带引号存储的值字面量先剥壳
/// 再判（r4 后字符串字面量仍存裸内容，此处兼容两种形态）。
fn stored_sql_expr_is_fragment(stored: &str) -> bool {
    let inner = if stored.len() >= 2 && stored.starts_with('\'') && stored.ends_with('\'') {
        &stored[1..stored.len() - 1]
    } else {
        stored
    };
    looks_like_sql_fragment(inner)
}

/// Issue #155 r4 阻塞1：赋值表达式是否确实产出 SQL 片段——字面量内容
/// 命中 `looks_like_sql_fragment`、`||` 拼接的任一侧为片段、引用已确认
/// 片段变量（`sql_fragment_vars` 或 `sql_expr_vars` 中片段内容）、或
/// `REPLACE()` 模板改写。普通字符串/数值赋值返回 false，不得标记。
fn expr_is_sql_fragment(expr: &ogsql_parser::ast::Expr, proc: &ProcedureInfo) -> bool {
    use ogsql_parser::ast::{Expr, Literal};
    match expr {
        Expr::Literal(Literal::String(s)) => looks_like_sql_fragment(s),
        Expr::Literal(_) => false,
        Expr::BinaryOp { op, left, right } if op == "||" => {
            expr_is_sql_fragment(left, proc) || expr_is_sql_fragment(right, proc)
        }
        Expr::PlVariable(name) | Expr::ColumnRef(name) if !name.is_empty() => {
            let v = ident_string(&name[name.len() - 1]).to_lowercase();
            proc.sql_fragment_vars.contains(&v)
                || proc.sql_expr_vars.get(&v).is_some_and(|s| stored_sql_expr_is_fragment(s))
        }
        Expr::FunctionCall { name, .. } => name.last().is_some_and(|n| n.eq_ignore_ascii_case("replace")),
        _ => false,
    }
}

/// Issue #155: concat 变量 → 占位符。`sql_fragment_vars`（IF/ELSIF/ELSE
/// 分支内赋值的变量）承载条件计算出的 SQL 片段 —— 发 `${}` 原文替换参数，
/// 由 Java 侧条件赋值产出最终文本；流不敏感的 `sql_expr_vars` 内联会丢
/// 分支条件并污染引号边界（`v_sql_usage`/`v_sql_diff` 缺陷根因）。
fn emit_concat_var(
    var_name: &str,
    proc: &mut ProcedureInfo,
    parts: &mut Vec<String>,
    params: &mut Vec<(String, bool)>,
) {
    if proc.sql_fragment_vars.contains(&var_name.to_lowercase()) {
        let java_name = snake_to_camel(var_name);
        parts.push(format!("${{{}}}", java_name));
        params.push((java_name, true));
        proc.inline_unquote_next = true;
        return;
    }
    // Issue #144 batch4d (Python `sql_expr_vars` 对偶): 字面量
    // 赋值的变量在 concat 中展开为 SQL 片段，不发参数。
    if let Some(inline) = proc.sql_expr_vars.get(&var_name.to_lowercase()).cloned() {
        // Issue #155 r4 阻塞2：字符串字面量值在**值位置**（`code = ` 之后）
        // 内联须保留引号语义（`'X'` → `code = 'X'`）；标识符位置
        // （`delete from ` 之后的表名）与 SQL 片段内容仍原文内联。
        let var_key = var_name.to_lowercase();
        let quote_value = proc.sql_expr_vars_str.contains(&var_key)
            && !is_identifier_context(parts)
            && !looks_like_sql_fragment(&inline);
        if quote_value {
            parts.push(format!("'{}'", inline.replace('\'', "''")));
        } else {
            parts.push(inline);
        }
        proc.inline_unquote_next = true;
        return;
    }
    if try_emit_pos_bind(parts, proc, var_name) {
        return;
    }
    let java_name = snake_to_camel(var_name);
    let is_identifier = is_identifier_context(parts);
    if is_identifier {
        parts.push(format!("${{{}}}", java_name));
    } else {
        parts.push(format!("#{{{}}}", java_name));
    }
    params.push((java_name, is_identifier));
    proc.inline_unquote_next = true;
}

/// Issue #155: concat/USING 绑定占位符的等价 Java 表达式若引用已离开作用域
/// 的 FOR-range 计数器（EXECUTE 位于循环外，`i`/`n` 等在方法级无声明），
/// mapper 实参会引用未声明变量导致 javac 失败 —— 将 `dot_access_exprs`
/// 中的表达式退化为 `null`（与 Python 丢弃该动态片段的降级语义对偶）。
fn null_out_of_scope_range_binds(proc: &mut ProcedureInfo, names: &[String]) {
    if proc.for_range_vars.is_empty() {
        return;
    }
    let norm = |s: &str| s.to_lowercase().replace('_', "");
    let active: std::collections::HashSet<String> = proc.active_range_fors.iter().map(|v| norm(v)).collect();
    static WORD_RE: OnceLock<Regex> = OnceLock::new();
    let word_re = WORD_RE.get_or_init(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").unwrap());
    let mut to_null: Vec<String> = Vec::new();
    for name in names {
        let Some(expr) = proc.dot_access_exprs.get(name) else { continue };
        let out_of_scope = word_re.find_iter(expr).any(|m| {
            let w = norm(m.as_str());
            proc.for_range_vars.iter().any(|v| norm(v) == w) && !active.contains(&w)
        });
        if out_of_scope {
            to_null.push(name.clone());
        }
    }
    for name in to_null {
        proc.dot_access_exprs.insert(name, "null".to_string());
    }
}

/// Issue #155: 预标记条件分支中被赋值的**SQL 片段**变量（lowercased 入
/// `sql_fragment_vars`）。递归覆盖嵌套 IF/CASE/Block/循环体，保证外层
/// concat 展平时内层条件赋值已被标记。
/// Issue #155 r4 阻塞1：标记条件收紧——仅当赋值表达式确实产出 SQL 片段
/// （`expr_is_sql_fragment`：片段字面量/片段拼接/已确认片段变量/REPLACE）
/// 才标记；分支内普通值变量（`v_val := 'Y'`、数值赋值）不标，仍走
/// `sql_expr_vars` 字面量内联（保留引号语义）。
fn mark_branch_assigned_vars(stmts: &[ogsql_parser::ast::plpgsql::PlStatement], proc: &mut ProcedureInfo) {
    use ogsql_parser::ast::plpgsql::PlStatement;
    for s in stmts {
        match s {
            PlStatement::Assignment { target, expression } => {
                if let Some(v) = extract_assignment_target_name(target) {
                    if expr_is_sql_fragment(expression, proc) {
                        proc.sql_fragment_vars.insert(v.to_lowercase());
                    }
                }
            }
            PlStatement::If(inner) => {
                mark_branch_assigned_vars(&inner.node.then_stmts, proc);
                for e in &inner.node.elsifs {
                    mark_branch_assigned_vars(&e.stmts, proc);
                }
                mark_branch_assigned_vars(&inner.node.else_stmts, proc);
            }
            PlStatement::Case(c) => {
                for w in &c.node.whens {
                    mark_branch_assigned_vars(&w.stmts, proc);
                }
                mark_branch_assigned_vars(&c.node.else_stmts, proc);
            }
            PlStatement::Block(b) => mark_branch_assigned_vars(&b.node.body, proc),
            PlStatement::Loop(l) => mark_branch_assigned_vars(&l.node.body, proc),
            PlStatement::While(w) => mark_branch_assigned_vars(&w.node.body, proc),
            PlStatement::For(f) => mark_branch_assigned_vars(&f.node.body, proc),
            PlStatement::ForEach(f) => mark_branch_assigned_vars(&f.node.body, proc),
            _ => {}
        }
    }
}

/// Issue #155: `v_sql := REPLACE(v_sql, ':token', expr)` —— 动态 SQL 模板
/// 的运行时占位符替换（如 `:element_name` → 列清单）。把模板中的 token
/// 改写为 `${expr}`/`#{expr}` 占位符并登记 concat_vars，使 mapper XML 与
/// EXECUTE 前 REPLACE 的语义一致。
fn apply_dynamic_sql_replace(var_name: &str, expression: &ogsql_parser::ast::Expr, proc: &mut ProcedureInfo) -> bool {
    use ogsql_parser::ast::{Expr, Literal};
    let Expr::FunctionCall { name, args, .. } = expression else { return false };
    if args.len() != 3 || !name.last().is_some_and(|n| n.eq_ignore_ascii_case("replace")) {
        return false;
    }
    let arg0_var = match &args[0] {
        Expr::PlVariable(n) | Expr::ColumnRef(n) if !n.is_empty() => ident_string(&n[n.len() - 1]),
        _ => String::new(),
    };
    if arg0_var.is_empty() || !arg0_var.eq_ignore_ascii_case(var_name) {
        return false;
    }
    let find = match &args[1] {
        Expr::Literal(Literal::String(s)) => s.clone(),
        _ => return false,
    };
    if find.is_empty() {
        return false;
    }
    // 替换文本是原始 SQL 片段 → `${}` 原文替换；记录变量名供 extra_params。
    let (placeholder, param_name) = match &args[2] {
        Expr::PlVariable(n) | Expr::ColumnRef(n) if !n.is_empty() => {
            let v = ident_string(&n[n.len() - 1]);
            proc.sql_fragment_vars.insert(v.to_lowercase());
            (format!("${{{}}}", snake_to_camel(&v)), snake_to_camel(&v))
        }
        other => {
            proc.concat_expr_counter += 1;
            let ph = format!("expr_{}", proc.concat_expr_counter);
            let java_expr = crate::expr::expr_to_java(other, proc);
            proc.dot_access_exprs.insert(ph.clone(), java_expr);
            (format!("${{{}}}", ph), ph)
        }
    };
    let Some(entry) = proc.dynamic_sql_templates.get_mut(var_name) else { return false };
    if !entry.0.contains(&find) {
        return false;
    }
    entry.0 = entry.0.replace(&find, &placeholder);
    if !entry.1.iter().any(|(n, _)| n == &param_name) {
        entry.1.push((param_name, true));
    }
    true
}

/// Issue #155: `:name` 命名绑定的字节区间（跳过 `::` cast、`:=`、数字
/// 序号 `:1` 与单词内冒号）。Oracle EXECUTE IMMEDIATE 的 USING 按绑定
/// 出现顺序位置对应。
fn named_bind_spans(sql: &str) -> Vec<(usize, usize)> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b':'
            && i + 1 < b.len()
            && (b[i + 1].is_ascii_alphabetic() || b[i + 1] == b'_')
            && !(i > 0 && b[i - 1] == b':')
            && !(i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
        {
            let mut j = i + 1;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            out.push((i, j));
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

/// USING 第 `pos`（1 基）实参 → MyBatis 占位符；字面量内联、变量 typed
/// `#{name}`、复杂实参复用合成 `argN` 绑定。
fn using_arg_replacement(
    pos: usize,
    using_args: &[ogsql_parser::ast::plpgsql::PlUsingArg],
    proc: &ProcedureInfo,
    synthesized_args: &[(usize, String)],
) -> Option<String> {
    let arg = using_args.get(pos.checked_sub(1)?)?;
    if let Some(sql_literal) = expr_to_sql_literal(&arg.argument) {
        return Some(sql_literal);
    }
    if let Some(arg_name) = extract_var_name_from_expr(&arg.argument) {
        let java_name = snake_to_camel(&arg_name);
        return Some(typed_using_placeholder(&arg_name, &java_name, proc));
    }
    synthesized_args.iter().find(|(p, _)| *p == pos).map(|(_, ph)| format!("#{{{}}}", ph))
}

/// Issue #155 r4 阻塞3：`:name` 绑定名 → USING 实参位置（1 基）。
/// 先按名字匹配——精确（忽略大小写）、去 `_` 后相等、`p_`/`v_` 前缀形态
/// （`seq_no` ↔ `p_seq_no`）、或 `_` 边界后缀（`b` ↔ `p_b`）；全部 USING
/// 实参都不匹配时返回 None，由调用方退回顺序消费。
fn find_using_pos_for_bind(bind: &str, using_args: &[ogsql_parser::ast::plpgsql::PlUsingArg]) -> Option<usize> {
    let bind_l = bind.to_lowercase();
    let bind_sq: String = bind_l.chars().filter(|c| *c != '_').collect();
    let suffix_hit =
        |arg_l: &str| -> bool { arg_l.ends_with(&format!("_{}", bind_l)) || bind_l.ends_with(&format!("_{}", arg_l)) };
    // Pass 1: 精确 / 去下划线相等（强匹配，跨全部实参取首个）。
    for (i, arg) in using_args.iter().enumerate() {
        let Some(name) = extract_var_name_from_expr(&arg.argument) else { continue };
        let n_l = name.to_lowercase();
        let n_sq: String = n_l.chars().filter(|c| *c != '_').collect();
        if n_l == bind_l || n_sq == bind_sq {
            return Some(i + 1);
        }
    }
    // Pass 2: `_` 边界后缀匹配（`p_`/`v_` 前缀参数 ↔ 裸绑定名）。
    for (i, arg) in using_args.iter().enumerate() {
        let Some(name) = extract_var_name_from_expr(&arg.argument) else { continue };
        if suffix_hit(&name.to_lowercase()) {
            return Some(i + 1);
        }
    }
    None
}

/// 把 `sql` 中 `:name` 命名绑定替换为对应 USING 实参占位符。
/// Issue #155 r4 阻塞3：位置绑定 `:1`/`:2`… 已按序号映射 USING[0]/[1]；
/// 命名绑定 `:name` 必须映射到**名字在 USING 中的实际位置**（`:b` →
/// `USING …, p_b` 的第 2 位），不得从位置 1 顺序重启——否则 `:1` + `:b`
/// 混用时 `:b` 错绑第一个实参、末位实参被静默丢弃。名字匹配不到的绑定
/// 退回 `start_pos` 起的顺序消费（保持旧行为兜底）。
/// 返回 (新 SQL, 下一个可用顺序位置)。
fn apply_named_binds(
    sql: &str,
    start_pos: usize,
    using_args: &[ogsql_parser::ast::plpgsql::PlUsingArg],
    proc: &ProcedureInfo,
    synthesized_args: &[(usize, String)],
) -> (String, usize) {
    let spans = named_bind_spans(sql);
    if spans.is_empty() {
        return (sql.to_string(), start_pos);
    }
    let mut out = String::with_capacity(sql.len());
    let mut last = 0;
    let mut fallback_pos = start_pos;
    for (s, e) in spans {
        out.push_str(&sql[last..s]);
        let bind_name = &sql[s + 1..e];
        let matched = find_using_pos_for_bind(bind_name, using_args);
        let pos = matched.unwrap_or(fallback_pos);
        if let Some(rep) = using_arg_replacement(pos, using_args, proc, synthesized_args) {
            out.push_str(&rep);
            if matched.is_none() {
                fallback_pos += 1;
            }
        } else {
            out.push_str(&sql[s..e]);
        }
        last = e;
    }
    out.push_str(&sql[last..]);
    (out, fallback_pos)
}

fn flatten_concat_inner(
    expr: &ogsql_parser::ast::Expr,
    proc: &mut ProcedureInfo,
    parts: &mut Vec<String>,
    params: &mut Vec<(String, bool)>,
) {
    use ogsql_parser::ast::{Expr, Literal};
    match expr {
        Expr::BinaryOp { left, op, right } if op == "||" => {
            flatten_concat_inner(left, proc, parts, params);
            flatten_concat_inner(right, proc, parts, params);
        }
        Expr::Literal(Literal::String(s)) => {
            // Issue #155 (Python `_inline_unquote_next` 对偶): 内联变量后下一
            // 字面量以 `'` 开头时去掉该引号——内联片段自带引号边界。
            if proc.inline_unquote_next && s.starts_with('\'') {
                parts.push(s[1..].to_string());
                proc.inline_unquote_next = false;
            } else {
                parts.push(s.clone());
            }
        }
        Expr::Literal(Literal::Integer(n)) => {
            parts.push(n.to_string());
        }
        Expr::Literal(Literal::Float(f)) => {
            parts.push(f.clone());
        }
        Expr::PlVariable(name) | Expr::ColumnRef(name) if name.len() >= 2 => {
            // Issue #144 batch1b: `s.diff_column`（游标 FOR 记录字段）→
            // `#{s_diff_column}` 占位符 + `s.get("diff_column")` 实参，
            // 而不是退化为裸 `diffColumn`（不存在的局部变量）。
            let root = ident_string(&name[0]);
            if is_record_field_ref(&root, proc) {
                let field = name[1..].iter().map(ident_string).collect::<Vec<_>>().join("_");
                let placeholder = record_field_placeholder(&root, &field, proc);
                parts.push(format!("#{{{}}}", placeholder));
                params.push((placeholder, false));
                return;
            }
            let var_name = ident_string(&name[name.len() - 1]);
            emit_concat_var(&var_name, proc, parts, params);
        }
        Expr::PlVariable(name) | Expr::ColumnRef(name) if !name.is_empty() => {
            let var_name = ident_string(&name[name.len() - 1]);
            emit_concat_var(&var_name, proc, parts, params);
        }
        _ => {
            // Issue #155: 非变量表达式（函数调用、算术等）落成绑定占位符——
            // 实参经 dot_access_exprs 携带等价 Java 表达式（Python
            // `_dot_access_exprs`/`vFuncExpr` 对偶），不再产生无绑定的
            // `#{expr_N}` 裸占位符。
            emit_concat_expr_placeholder(expr, proc, parts, params);
        }
    }
}

/// 为 concat 中的任意表达式发射 `${expr_N}`/`#{expr_N}` 占位符，并把等价
/// Java 表达式登记到 `dot_access_exprs`，使 mapper 实参与 XML 占位符绑定。
fn emit_concat_expr_placeholder(
    expr: &ogsql_parser::ast::Expr,
    proc: &mut ProcedureInfo,
    parts: &mut Vec<String>,
    params: &mut Vec<(String, bool)>,
) {
    let is_identifier = is_identifier_context(parts);
    proc.concat_expr_counter += 1;
    let ph = format!("expr_{}", proc.concat_expr_counter);
    let java_expr = crate::expr::expr_to_java(expr, proc);
    proc.dot_access_exprs.insert(ph.clone(), java_expr);
    if is_identifier {
        parts.push(format!("${{{}}}", ph));
    } else {
        parts.push(format!("#{{{}}}", ph));
    }
    params.push((ph, is_identifier));
    proc.inline_unquote_next = true;
}

/// Issue #144 batch4d (Python `_uph_for` 对偶): EXECUTE USING 实参 →
/// 类型化 `#{name, jdbcType=…, javaType=…}` 占位符；类型不可解析时退化为
/// 裸 `#{name}`。
fn typed_using_placeholder(arg_name: &str, java_name: &str, proc: &ProcedureInfo) -> String {
    let lower = arg_name.to_lowercase();
    let squashed = |s: &str| s.to_lowercase().replace('_', "");
    for p in &proc.parameters {
        if squashed(&p.name) == squashed(arg_name) {
            let jdbc = crate::type_map::sql_type_to_jdbc(&p.sql_type).unwrap_or("VARCHAR");
            return format!("#{{{}, jdbcType={}, javaType={}}}", java_name, jdbc, p.java_type);
        }
    }
    if let Some(jt) = proc
        .local_vars
        .get(&lower)
        .or_else(|| proc.local_vars.get(arg_name))
        .or_else(|| proc.out_local_vars.get(&lower))
        .or_else(|| proc.out_local_vars.get(arg_name))
    {
        let jdbc = crate::type_map::java_type_to_jdbc(jt);
        return format!("#{{{}, jdbcType={}, javaType={}}}", java_name, jdbc, jt);
    }
    format!("#{{{}}}", java_name)
}

/// `$k` 绝对位置 → USING 实参占位符（1 基；越界返回 None，保留 `$k` 由
/// mapper 守卫丢弃片段）。
fn using_placeholder_for_pos(
    pos: u32,
    using_args: &[ogsql_parser::ast::plpgsql::PlUsingArg],
    proc: &ProcedureInfo,
) -> Option<String> {
    let arg = using_args.get(pos.checked_sub(1)? as usize)?;
    if let Some(sql_literal) = expr_to_sql_literal(&arg.argument) {
        return Some(sql_literal);
    }
    let name = extract_var_name_from_expr(&arg.argument)?;
    let java_name = snake_to_camel(&name);
    Some(typed_using_placeholder(&name, &java_name, proc))
}

fn handle_resolved_execute_sql(
    proc: &mut ProcedureInfo,
    sql_template: &str,
    concat_vars: &[(String, bool)],
    execute: &ogsql_parser::ast::plpgsql::PlExecuteStmt,
    ctx: &mut StatementContext,
    var_name: &str,
) {
    let mut clean_sql = sql_template.to_string();
    let dml_type = detect_dml_type(&clean_sql);
    if let Some(dml_type) = dml_type {
        // Issue #144 batch4d: 模板中的 `$k` 位置绑定标记在 USING 位置替换前
        // 计数 —— 动态条件片段的 `$k` 以「模板峰值 + 累计偏移」映射到 USING
        // 实参位置（Python `_bind_off` 对偶）。
        let bind_mark_re = regex::Regex::new(r"\$(\d+)").unwrap();
        let template_bind_max =
            bind_mark_re.captures_iter(&clean_sql).filter_map(|c| c[1].parse::<u32>().ok()).max().unwrap_or(0);
        // Issue #155: 非字面量/非变量 USING 实参（数组元素 `coll(i)` 等）合成
        // `argN` 绑定参数——Java 实参经 dot_access_exprs 携带，避免 `:N` 残留
        // 落成 mapper 侧无绑定的 `#{argN}`。
        let mut synthesized_args: Vec<(usize, String)> = Vec::new();
        for (i, arg) in execute.using_args.iter().enumerate() {
            let pos = i + 1;
            let pos_re = regex::Regex::new(&format!(r"(?::|\$){}(\b|[^0-9])", pos)).unwrap();
            if let Some(sql_literal) = expr_to_sql_literal(&arg.argument) {
                clean_sql = pos_re
                    .replace_all(&clean_sql, |caps: &regex::Captures| format!("{}{}", sql_literal, &caps[1]))
                    .to_string();
            } else if let Some(arg_name) = extract_var_name_from_expr(&arg.argument) {
                let java_name = snake_to_camel(&arg_name);
                let uph = typed_using_placeholder(&arg_name, &java_name, proc);
                clean_sql =
                    pos_re.replace_all(&clean_sql, |caps: &regex::Captures| format!("{}{}", uph, &caps[1])).to_string();
            } else {
                proc.concat_expr_counter += 1;
                let ph = format!("argx{}", proc.concat_expr_counter);
                let java_expr = crate::expr::expr_to_java(&arg.argument, proc);
                proc.dot_access_exprs.insert(ph.clone(), java_expr);
                clean_sql = pos_re
                    .replace_all(&clean_sql, |caps: &regex::Captures| format!("#{{{}}}{}", ph, &caps[1]))
                    .to_string();
                synthesized_args.push((pos, ph));
            }
        }

        // Issue #155: concat/USING 合成绑定若引用已出作用域的 FOR-range
        // 计数器，退化为 null 实参避免 javac 未声明变量错误。
        {
            let bind_names: Vec<String> = concat_vars
                .iter()
                .map(|(n, _)| n.clone())
                .chain(synthesized_args.iter().map(|(_, ph)| ph.clone()))
                .collect();
            null_out_of_scope_range_binds(proc, &bind_names);
        }

        // Issue #155: `:name` 命名绑定按出现顺序对应 USING 实参位置
        // （`:seq_no`/`:data_date` 等——此前原样残留进 mapper XML）。
        let (named_sql, named_next) = apply_named_binds(&clean_sql, 1, &execute.using_args, proc, &synthesized_args);
        clean_sql = named_sql;
        let mut named_next_pos = named_next;

        let semantic_key = execute.parsed_query.as_ref().and_then(|q| extract_dml_target_table(q));
        let method_id = dml_method_name(
            match dml_type {
                DmlType::Select => "select",
                DmlType::Insert => "insert",
                DmlType::Update => "update",
                DmlType::Delete => "delete",
            },
            &proc.proc_name,
            ctx,
            semantic_key.as_deref(),
        );

        let mut extra_params: Vec<(String, String)> = Vec::new();
        for (java_name, _is_ident) in concat_vars {
            if java_name.starts_with("expr_") && !proc.dot_access_exprs.contains_key(java_name) {
                continue;
            }
            let (var_type, _is_out) = resolve_var_type(proc, java_name);
            if !extra_params.iter().any(|(n, _)| n == java_name) {
                extra_params.push((java_name.clone(), var_type.to_string()));
            }
        }
        for arg in &execute.using_args {
            if expr_to_sql_literal(&arg.argument).is_some() {
                continue;
            }
            if let Some(arg_name) = extract_var_name_from_expr(&arg.argument) {
                let java_name = snake_to_camel(&arg_name);
                if !extra_params.iter().any(|(n, _)| n == &java_name) {
                    let (var_type, _is_out) = resolve_var_type(proc, &arg_name);
                    extra_params.push((java_name, var_type.to_string()));
                }
            }
        }
        for (_, ph) in &synthesized_args {
            if !extra_params.iter().any(|(en, _)| en == ph) {
                extra_params.push((ph.clone(), "Object".to_string()));
            }
        }

        let mut dynamic_conditions = collect_dynamic_conditions(proc, var_name);
        // Issue #144 batch4d: 片段内 `:pos` 字面量实参内联、`$k` 按
        // 「模板绑定峰值 + 累计片段偏移」映射到 USING 位置（Python
        // `_process_execute` 动态条件重写对偶）。未解析的 `$k` 保留，
        // 由 mapper 侧守卫丢弃该片段。
        let mut bind_off = template_bind_max;
        for dc in &mut dynamic_conditions {
            // Issue #155: 片段内 `:name` 命名绑定续接模板已消费的 USING 位置。
            let (named_frag, next_pos) =
                apply_named_binds(&dc.sql_fragment, named_next_pos, &execute.using_args, proc, &synthesized_args);
            dc.sql_fragment = named_frag;
            named_next_pos = next_pos;
            for (i, arg) in execute.using_args.iter().enumerate() {
                let pos = i + 1;
                let lit_re = regex::Regex::new(&format!(r":\s*{}\b", pos)).unwrap();
                if lit_re.is_match(&dc.sql_fragment) {
                    if let Some(sql_literal) = expr_to_sql_literal(&arg.argument) {
                        dc.sql_fragment = lit_re.replace(&dc.sql_fragment, sql_literal.as_str()).to_string();
                    }
                }
            }
            let marks: Vec<u32> =
                bind_mark_re.captures_iter(&dc.sql_fragment).filter_map(|c| c[1].parse::<u32>().ok()).collect();
            let mut uniq = marks.clone();
            uniq.sort_unstable();
            uniq.dedup();
            for k in uniq {
                let abs_pos = bind_off + k;
                // Issue #155: 复杂 USING 实参（数组元素等）已在 clean_sql/base_sql
                // 阶段合成 `argN` 绑定参数 —— 片段内 `$k` 复用同一占位符。
                let uph = synthesized_args
                    .iter()
                    .find(|(p, _)| *p == abs_pos as usize)
                    .map(|(_, ph)| format!("#{{{}}}", ph))
                    .or_else(|| using_placeholder_for_pos(abs_pos, &execute.using_args, proc));
                if let Some(uph) = uph {
                    let re = regex::Regex::new(&format!(r"\${}\b", k)).unwrap();
                    dc.sql_fragment = re.replace_all(&dc.sql_fragment, uph.as_str()).to_string();
                }
            }
            if let Some(mx) = marks.iter().max() {
                bind_off += mx;
            }
        }
        // base_sql 是 mapper 实际渲染的 SQL —— 同样要消费 `$k`/`:N`
        // USING 位置替换（Python `_apply_using_args_to_sql` 对 base 同样生效）。
        let mut base_sql = resolve_dynamic_sql_text(proc, var_name).unwrap_or_default();
        for (i, arg) in execute.using_args.iter().enumerate() {
            let pos = i + 1;
            let pos_re = regex::Regex::new(&format!(r"(?::|\$){}(\b|[^0-9])", pos)).unwrap();
            if let Some(sql_literal) = expr_to_sql_literal(&arg.argument) {
                base_sql = pos_re
                    .replace_all(&base_sql, |caps: &regex::Captures| format!("{}{}", sql_literal, &caps[1]))
                    .to_string();
            } else if let Some(arg_name) = extract_var_name_from_expr(&arg.argument) {
                let java_name = snake_to_camel(&arg_name);
                let uph = typed_using_placeholder(&arg_name, &java_name, proc);
                base_sql =
                    pos_re.replace_all(&base_sql, |caps: &regex::Captures| format!("{}{}", uph, &caps[1])).to_string();
            } else if let Some((_, ph)) = synthesized_args.iter().find(|(p, _)| *p == pos) {
                let ph = ph.clone();
                base_sql = pos_re
                    .replace_all(&base_sql, |caps: &regex::Captures| format!("#{{{}}}{}", ph, &caps[1]))
                    .to_string();
            }
        }
        // Issue #155: base_sql 与 clean_sql 同模板 —— 同样消费 `:name` 绑定。
        let (named_base, _) = apply_named_binds(&base_sql, 1, &execute.using_args, proc, &synthesized_args);
        base_sql = named_base;

        // Issue #144 batch1b: 记录字段占位符（#{s_diff_column}）可能来自
        // concat_vars 之外的链式片段 —— 扫描模板与条件片段补 extra_params。
        let frag_texts: Vec<&str> = dynamic_conditions.iter().map(|dc| dc.sql_fragment.as_str()).collect();
        let mut scan_texts: Vec<&str> = vec![clean_sql.as_str(), base_sql.as_str()];
        scan_texts.extend(frag_texts);
        append_dot_access_params(proc, &scan_texts, &mut extra_params);

        // Issue #155: 模板/条件片段/base_sql 中的 expr_N/argxN 占位符经
        // dot_access_exprs 解析为 mapper 实参 —— 同样需做出作用域检查。
        {
            static PH_RE: OnceLock<Regex> = OnceLock::new();
            let ph_re = PH_RE.get_or_init(|| Regex::new(r"[#\$]\{(expr_\d+|argx\d+)\}").unwrap());
            let mut names: Vec<String> = Vec::new();
            for t in &scan_texts {
                for caps in ph_re.captures_iter(t) {
                    let n = caps[1].to_string();
                    if !names.contains(&n) {
                        names.push(n);
                    }
                }
            }
            null_out_of_scope_range_binds(proc, &names);
        }

        proc.dml_statements.push(DmlStatement {
            sql_type: dml_type,
            method_id: method_id.clone(),
            sql_text: clean_sql.clone(),
            result_type: None,
            returns_list: false,
            extra_params,
            dynamic_conditions,
            base_sql,
            ..Default::default()
        });
        push_logic_line(proc, format!("mapper.{}({});", method_id, build_mapper_call_args(proc)));
    } else {
        push_logic_line(proc, format!("// SQL: {}", clean_sql.replace('\n', " ")));
    }
}

fn process_execute_stmt(
    execute: &ogsql_parser::ast::plpgsql::PlExecuteStmt,
    proc: &mut ProcedureInfo,
    ctx: &mut StatementContext,
) {
    use ogsql_parser::ast::Expr;

    if let Some(parsed_query) = &execute.parsed_query {
        let formatter = ogsql_parser::SqlFormatter::new();
        let sql_text = formatter.format_statement(parsed_query);
        let upper_sql = sql_text.trim_start().to_uppercase();

        if upper_sql.starts_with("SAVEPOINT") {
            let sp_name = sql_text.trim()["SAVEPOINT".len()..].trim();
            push_logic_line(
                proc,
                format!(
                    "// SAVEPOINT {} — handled via JDBC Connection.setSavepoint() in @Transactional context",
                    sp_name
                ),
            );
            return;
        }
        if upper_sql.starts_with("ROLLBACK TO SAVEPOINT") {
            let sp_name = sql_text.trim()["ROLLBACK TO SAVEPOINT".len()..].trim();
            push_logic_line(proc, format!("// ROLLBACK TO SAVEPOINT {} — handled via JDBC Connection.rollback(Savepoint) in @Transactional context", sp_name));
            return;
        }
        if upper_sql.starts_with("RELEASE SAVEPOINT") {
            let sp_name = sql_text.trim()["RELEASE SAVEPOINT".len()..].trim();
            push_logic_line(
                proc,
                format!("// RELEASE SAVEPOINT {} — not needed in Spring @Transactional context", sp_name),
            );
            return;
        }

        let dml_type = detect_dml_type(&sql_text);

        if dml_type == Some(DmlType::Select) && execute.into_targets.is_empty() {
            push_logic_line(proc, format!("// PERFORM: {};", sql_text.replace('\n', " ")));
            ctx.unresolved_calls.push(UnresolvedCall {
                caller: format!("{}.{}", proc.package, proc.proc_name),
                callee: format!("PERFORM {}", sql_text.replace('\n', " ")),
                caller_file: proc.source_file.clone(),
                args: String::new(),
                hint: "add the defining SQL file to fluxgauss.yaml sources".to_string(),
                caller_line: 0,
            });
            return;
        }

        let mut clean_sql = sql_text.clone();
        for p in &proc.parameters {
            let jn = snake_to_camel(&p.name);
            let jdbc = sql_type_to_jdbc(&p.sql_type);
            let java = &p.java_type;
            let placeholder = match (jdbc, java) {
                (Some(_j), jt) if !jt.is_empty() => format!("#{{{}}}", jn),
                _ => format!("#{{{}}}", jn),
            };
            let re = regex::Regex::new(&format!(r"(?i)\b{}\b", regex::escape(&p.name))).unwrap();
            clean_sql = re.replace_all(&clean_sql, placeholder.as_str()).to_string();
        }
        for (var_name, var_java_type) in &proc.local_vars {
            let jn = snake_to_camel(var_name);
            let is_map = var_java_type.contains("Map<");
            if is_map {
                let dotted_re = regex::Regex::new(&format!(r"(?i)\b{}\s*\.\s*(\w+)", regex::escape(var_name))).unwrap();
                clean_sql = dotted_re
                    .replace_all(&clean_sql, |caps: &regex::Captures| {
                        let field = &caps[1];
                        let field_camel = snake_to_camel(field);
                        format!("#{{{}.{}}}", jn, field_camel)
                    })
                    .to_string();
                let bare_re = regex::Regex::new(&format!(r"(?i)\b{}\b", regex::escape(var_name))).unwrap();
                clean_sql = bare_re.replace_all(&clean_sql, format!("#{{{}}}", jn).as_str()).to_string();
            } else {
                let jdbc = java_type_to_jdbc(var_java_type);
                let placeholder = if !jdbc.is_empty() && !var_java_type.is_empty() {
                    format!("#{{{}, jdbcType={}, javaType={}}}", jn, jdbc, var_java_type)
                } else {
                    format!("#{{{}}}", jn)
                };
                let re = regex::Regex::new(&format!(r"(?i)\b{}\b", regex::escape(var_name))).unwrap();
                clean_sql = re.replace_all(&clean_sql, placeholder.as_str()).to_string();
            }
        }
        clean_sql = cast_regex().replace_all(&clean_sql, "").to_string();

        for (i, arg) in execute.using_args.iter().enumerate() {
            let pos = i + 1;
            if let Some(arg_name) = extract_var_name_from_expr(&arg.argument) {
                let java_name = snake_to_camel(&arg_name);
                let mut jdbc = None;
                let mut java = None;
                for p in &proc.parameters {
                    if p.name.eq_ignore_ascii_case(&arg_name) {
                        jdbc = sql_type_to_jdbc(&p.sql_type);
                        java = Some(p.java_type.clone());
                        break;
                    }
                }
                if jdbc.is_none() {
                    if let Some(var_java_type) = proc.local_vars.get(&arg_name.to_lowercase()) {
                        java = Some(var_java_type.clone());
                        jdbc = Some(java_type_to_jdbc(var_java_type));
                    }
                }
                let placeholder = if let (Some(j), Some(jt)) = (jdbc, java) {
                    format!("#{{{}, jdbcType={}, javaType={}}}", java_name, j, jt)
                } else {
                    format!("#{{{}}}", java_name)
                };
                let re = regex::Regex::new(&format!(r"\${}(\D|$)", pos)).unwrap();
                clean_sql = re
                    .replace_all(&clean_sql, |caps: &regex::Captures| format!("{}{}", placeholder, &caps[1]))
                    .to_string();
            }
        }

        for arg in &execute.using_args {
            if let Some(arg_name) = extract_var_name_from_expr(&arg.argument) {
                let java_name = snake_to_camel(&arg_name);
                let mut jdbc = None;
                let mut java = None;
                for p in &proc.parameters {
                    if p.name.eq_ignore_ascii_case(&arg_name) {
                        jdbc = sql_type_to_jdbc(&p.sql_type);
                        java = Some(p.java_type.clone());
                        break;
                    }
                }
                if jdbc.is_none() {
                    if let Some(var_java_type) = proc.local_vars.get(&arg_name.to_lowercase()) {
                        java = Some(var_java_type.clone());
                        jdbc = Some(java_type_to_jdbc(var_java_type));
                    }
                }
                let placeholder = if let (Some(j), Some(jt)) = (jdbc, java) {
                    format!("#{{{}, jdbcType={}, javaType={}}}", java_name, j, jt)
                } else {
                    format!("#{{{}}}", java_name)
                };
                let re = regex::Regex::new(&format!(r"(?i)\b{}\b", regex::escape(&arg_name))).unwrap();
                clean_sql = re.replace_all(&clean_sql, placeholder.as_str()).to_string();
            }
        }

        let dml_type = dml_type.unwrap_or(DmlType::Select);
        let semantic_key = execute.parsed_query.as_ref().and_then(|q| extract_dml_target_table(q));
        let method_id = dml_method_name(
            match dml_type {
                DmlType::Select => "select",
                DmlType::Insert => "insert",
                DmlType::Update => "update",
                DmlType::Delete => "delete",
            },
            &proc.proc_name,
            ctx,
            semantic_key.as_deref(),
        );
        let args = build_mapper_call_args(proc);

        if !execute.into_targets.is_empty() {
            let var_names: Vec<String> = execute.into_targets.iter().filter_map(extract_var_name_from_expr).collect();
            let is_out_param = |var_name: &str, proc: &ProcedureInfo| -> bool {
                proc.parameters.iter().any(|p| p.name == var_name && p.is_out())
            };

            if var_names.len() == 1 && execute.into_targets.len() == 1 {
                let var_name = &var_names[0];
                let var_java = snake_to_camel(var_name);
                if is_out_param(var_name, proc) {
                    proc.dml_statements.push(DmlStatement {
                        sql_type: dml_type,
                        method_id: method_id.clone(),
                        sql_text: clean_sql,
                        result_type: Some("Object".to_string()),
                        ..Default::default()
                    });
                    push_logic_line(proc, out_param_set_expr(&var_java, method_id.as_str(), args.as_str(), proc));
                } else {
                    let declared_type =
                        proc.local_vars.get(&var_name.to_lowercase()).cloned().unwrap_or_else(|| "Object".to_string());
                    let java_type = infer_select_result_type(&declared_type, &clean_sql);
                    proc.dml_statements.push(DmlStatement {
                        sql_type: dml_type,
                        method_id: method_id.clone(),
                        sql_text: clean_sql,
                        result_type: Some(java_type.clone()),
                        ..Default::default()
                    });
                    let original_java_type = proc.local_vars.get(&var_name.to_lowercase()).cloned().unwrap_or_default();
                    push_logic_line(
                        proc,
                        if java_type.contains("Map") {
                            // Issue #192: zero rows must NULL the target,
                            // not keep its previous value.
                            format!(
                                "{{ var _row = mapper.{}({}); if (_row != null) {{ {} = _row; }} else {{ {} = null; }} }}",
                                method_id, args, var_java, var_java
                            )
                        } else if matches!(dml_type, DmlType::Select)
                            && matches!(declared_type.as_str(), "int" | "Integer" | "long" | "Long")
                        {
                            // Boxed Integer/Long can hold NULL on zero rows;
                            // primitive int/long cannot — keep the zero.
                            let lit = if declared_type == "Long" { "1L" } else { "1" };
                            let nil = if matches!(declared_type.as_str(), "Integer" | "Long") { "null" } else { "0" };
                            format!(
                                "{{ var _row = mapper.{}({}); {} = (_row != null ? {} : {}); }}",
                                method_id, args, var_java, lit, nil
                            )
                        } else if java_type != original_java_type {
                            // Type-mismatch fallback keeps a String temp; on
                            // zero rows a nullable target is nulled so a stale
                            // value cannot survive (issue #192). Primitive
                            // targets cannot hold null — leave them untouched.
                            let target_nullable = !matches!(
                                original_java_type.as_str(),
                                "int" | "long" | "double" | "float" | "boolean" | "short" | "byte"
                            );
                            if target_nullable {
                                format!(
                                    "String _{} = mapper.{}({}); if (_{} == null) {{ {} = null; }}",
                                    var_name, method_id, args, var_name, var_java
                                )
                            } else {
                                format!("String _{} = mapper.{}({});", var_name, method_id, args)
                            }
                        } else {
                            format!("{} = mapper.{}({});", var_java, method_id, args)
                        },
                    );
                }
            } else {
                let var_name = next_select_var_name(proc);
                proc.dml_statements.push(DmlStatement {
                    sql_type: dml_type,
                    method_id: method_id.clone(),
                    sql_text: clean_sql,
                    result_type: Some("Map<String, Object>".to_string()),
                    ..Default::default()
                });
                push_logic_line(proc, format!("Map<String, Object> {} = mapper.{}({});", var_name, method_id, args));
                proc.imports.insert("import java.util.Map;".to_string());
                // Add null guard for row extraction
                if !execute.into_targets.is_empty() {
                    push_logic_line(proc, format!("if ({} != null) {{", var_name));
                }

                for target in &execute.into_targets {
                    if let Some(field_name) = extract_var_name_from_expr(target) {
                        let field_java = snake_to_camel(&field_name);
                        let field_type = proc
                            .local_vars
                            .get(&field_name.to_lowercase())
                            .cloned()
                            .unwrap_or_else(|| "Object".to_string());
                        let cast = if field_type != "Object" { format!("({}) ", field_type) } else { String::new() };
                        push_logic_line(proc, format!("{} = {}_row.get(\"{}\");", field_java, cast, field_name));
                    } else if let Some((parent, field)) = extract_dotted_ref_from_expr(target) {
                        let parent_java = snake_to_camel(&parent);
                        let field_java = snake_to_camel(&field);
                        let field_type = proc
                            .local_vars
                            .get(&parent.to_lowercase())
                            .cloned()
                            .unwrap_or_else(|| "Object".to_string());
                        let cast = if field_type != "Object" && field_type != "Map<String, Object>" {
                            format!("({}) ", field_type)
                        } else {
                            String::new()
                        };
                        push_logic_line(
                            proc,
                            format!(
                                "{}.put(\"{}\", {}{}.get(\"{}\"));",
                                parent_java, field_java, cast, var_name, field
                            ),
                        );
                    }
                }

                if !execute.into_targets.is_empty() {
                    // Issue #192: zero rows must NULL every INTO target.
                    push_logic_line(proc, "} else {".to_string());
                    for target in &execute.into_targets {
                        if let Some(field_name) = extract_var_name_from_expr(target) {
                            let (field_type, is_out) = resolve_var_type(proc, &field_name);
                            if is_primitive_java_type(field_type) {
                                continue;
                            }
                            let field_java = snake_to_camel(&field_name);
                            if is_out {
                                push_logic_line(proc, format!("    {}.set(null);", field_java));
                            } else {
                                push_logic_line(proc, format!("    {} = null;", field_java));
                            }
                        } else if let Some((parent, field)) = extract_dotted_ref_from_expr(target) {
                            push_logic_line(
                                proc,
                                format!("    {}.put(\"{}\", null);", snake_to_camel(&parent), snake_to_camel(&field)),
                            );
                        }
                    }
                    push_logic_line(proc, "}".to_string());
                }
            }
        } else {
            let result_type =
                if matches!(dml_type, DmlType::Select) { Some("Map<String, Object>".to_string()) } else { None };
            proc.dml_statements.push(DmlStatement {
                sql_type: dml_type,
                method_id: method_id.clone(),
                sql_text: clean_sql,
                result_type,
                ..Default::default()
            });
            push_logic_line(proc, format!("mapper.{}({});", method_id, args));
        }
        return;
    }

    match &execute.string_expr {
        Expr::Literal(ogsql_parser::ast::Literal::String(s)) => {
            let sql_text = s.clone();
            let dml_type = detect_dml_type(&sql_text);
            if let Some(dml_type) = dml_type {
                let method_id = dml_method_name(
                    match dml_type {
                        DmlType::Select => "select",
                        DmlType::Insert => "insert",
                        DmlType::Update => "update",
                        DmlType::Delete => "delete",
                    },
                    &proc.proc_name,
                    ctx,
                    None,
                );
                let args = build_mapper_call_args(proc);
                let clean_sql = clean_sql_for_mapper(&sql_text, dml_type);
                let is_select = matches!(dml_type, DmlType::Select);

                if is_select {
                    let into_var = extract_into_var_from_text(&sql_text);
                    let into_vars_count = extract_into_var_count_from_text(&sql_text);

                    if let Some(var_name) = &into_var {
                        let is_out = proc.parameters.iter().any(|p| p.name == *var_name && p.is_out());
                        if is_out {
                            let var_java = snake_to_camel(var_name);
                            proc.dml_statements.push(DmlStatement {
                                sql_type: dml_type,
                                method_id: method_id.clone(),
                                sql_text: clean_sql,
                                result_type: Some("Object".to_string()),
                                ..Default::default()
                            });
                            push_logic_line(
                                proc,
                                out_param_set_expr(&var_java, method_id.as_str(), args.as_str(), proc),
                            );
                        } else {
                            let var_java = snake_to_camel(var_name);
                            let declared_type = proc
                                .local_vars
                                .get(&var_name.to_lowercase())
                                .cloned()
                                .unwrap_or_else(|| "Object".to_string());
                            let java_type = infer_select_result_type(&declared_type, &clean_sql);
                            proc.dml_statements.push(DmlStatement {
                                sql_type: dml_type,
                                method_id: method_id.clone(),
                                sql_text: clean_sql,
                                result_type: Some(java_type.clone()),
                                ..Default::default()
                            });
                            push_logic_line(
                                proc,
                                if java_type != declared_type {
                                    format!("String _{} = mapper.{}({});", var_name, method_id, args)
                                } else {
                                    format!("{} = mapper.{}({});", var_java, method_id, args)
                                },
                            );
                        }
                    } else if into_vars_count > 1 {
                        let var_name = next_select_var_name(proc);
                        proc.dml_statements.push(DmlStatement {
                            sql_type: dml_type,
                            method_id: method_id.clone(),
                            sql_text: clean_sql,
                            result_type: Some("Map<String, Object>".to_string()),
                            ..Default::default()
                        });
                        push_logic_line(
                            proc,
                            format!("Map<String, Object> {} = mapper.{}({});", var_name, method_id, args),
                        );
                        proc.imports.insert("import java.util.Map;".to_string());
                    } else {
                        proc.dml_statements.push(DmlStatement {
                            sql_type: dml_type,
                            method_id: method_id.clone(),
                            sql_text: clean_sql,
                            result_type: Some("Map<String, Object>".to_string()),
                            ..Default::default()
                        });
                        let var_name = next_result_var_name(proc);
                        push_logic_line(
                            proc,
                            format!("List<Map<String, Object>> {} = mapper.{}({});", var_name, method_id, args),
                        );
                        proc.imports.insert("import java.util.List;".to_string());
                        proc.imports.insert("import java.util.Map;".to_string());
                    }
                } else {
                    proc.dml_statements.push(DmlStatement {
                        sql_type: dml_type,
                        method_id: method_id.clone(),
                        sql_text: clean_sql,
                        result_type: None,
                        ..Default::default()
                    });
                    push_logic_line(proc, format!("mapper.{}({});", method_id, args));
                }
            } else {
                push_logic_line(proc, format!("// SQL: {}", sql_text.replace('\n', " ")));
            }
        }
        Expr::ColumnRef(name) | Expr::PlVariable(name) if name.len() == 1 => {
            let var_name = ident_string(&name[0]);
            if let Some((sql_template, concat_vars)) = proc.dynamic_sql_templates.get(&var_name).cloned() {
                handle_resolved_execute_sql(proc, &sql_template, &concat_vars, execute, ctx, &var_name);
            } else {
                push_logic_line(proc, format!("// TODO: EXECUTE {} — could not resolve SQL string", var_name));
            }
        }
        Expr::BinaryOp { op, .. } if op == "||" => {
            if let Some((sql_template, concat_vars)) = flatten_concat(&execute.string_expr, proc) {
                handle_resolved_execute_sql(proc, &sql_template, &concat_vars, execute, ctx, "");
                return;
            }
            push_logic_line(proc, "// TODO: EXECUTE dynamic SQL — could not resolve SQL string".to_string());
        }
        _ => {
            push_logic_line(proc, "// TODO: EXECUTE dynamic SQL — could not resolve SQL string".to_string());
        }
    }
}

fn process_sql_statement(
    statement: &ogsql_parser::ast::Statement,
    sql_text: &str,
    proc: &mut ProcedureInfo,
    ctx: &mut StatementContext,
) {
    use ogsql_parser::ast::Expr;
    use ogsql_parser::ast::SelectTarget;
    use ogsql_parser::ast::Statement;
    match statement {
        Statement::Select(select_stmt) => {
            let into_targets = &select_stmt.node.into_targets;
            let semantic_key = extract_dml_target_table(statement);
            let method_id = dml_method_name("select", &proc.proc_name, ctx, semantic_key.as_deref());
            let clean_sql = clean_sql_for_mapper(sql_text, DmlType::Select);
            let args = build_mapper_call_args(proc);

            if into_targets.as_ref().is_some_and(|t| !t.is_empty()) {
                let targets = into_targets.as_ref().unwrap();

                // Extract simple variable names from INTO targets
                let var_names: Vec<String> = targets
                    .iter()
                    .filter_map(|t| {
                        if let SelectTarget::Expr(expr, _) = t {
                            match expr {
                                Expr::ColumnRef(name) | Expr::PlVariable(name) if name.len() == 1 => {
                                    return Some(ident_string(&name[0]));
                                }
                                _ => {}
                            }
                        }
                        None
                    })
                    .collect();

                let is_out_param = |var_name: &str, proc: &ProcedureInfo| -> bool {
                    proc.parameters.iter().any(|p| p.name == var_name && p.is_out())
                };

                let (result_type, java_line, row_var_name, returns_list) = if var_names.len() == 1 && targets.len() == 1
                {
                    let var_name = &var_names[0];
                    let var_java = snake_to_camel(var_name);

                    if is_out_param(var_name, proc) {
                        let line = out_param_set_expr(&var_java, method_id.as_str(), args.as_str(), proc);
                        ("Object".to_string(), line, String::new(), false)
                    } else {
                        // A local promoted to `AtomicReference<T>` for OUT-arg
                        // use is declared as the wrapper — assigning the bare
                        // mapper `_val` (Object) needs `.set((T) _val)`.
                        if let Some(ar_inner) = proc.out_local_vars.get(&var_name.to_lowercase()).cloned() {
                            // Issue #192: zero rows must NULL the carrier —
                            // skipping the `.set` leaves the seed value.
                            let line = format!(
                                "{{ Object _val = mapper.{}({}); if (_val != null) {{ {}.set(({}) _val); }} else {{ {}.set(null); }} }}",
                                method_id, args, var_java, ar_inner, var_java
                            );
                            ("Object".to_string(), line, String::new(), false)
                        } else {
                            let declared_type = proc
                                .local_vars
                                .get(&var_name.to_lowercase())
                                .cloned()
                                .unwrap_or_else(|| "Object".to_string());
                            // Issue #124: `SELECT ... BULK COLLECT INTO coll` (or a
                            // plain INTO targeting a record-collection variable)
                            // assigns the mapper's row list directly.
                            if declared_type.contains("List<") && declared_type.contains("Map") {
                                proc.imports.insert("import java.util.List;".to_string());
                                proc.imports.insert("import java.util.Map;".to_string());
                                let line = format!("{} = mapper.{}({});", var_java, method_id, args);
                                ("List<Map<String, Object>>".to_string(), line, String::new(), true)
                            } else {
                                let rt = infer_select_result_type(&declared_type, &clean_sql);
                                // Issue #192: a zero-row result (mapper null)
                                // must assign NULL to the target — PL/pgSQL
                                // SELECT INTO sets FOUND=false and NULLs the
                                // targets. Primitive-typed targets cannot hold
                                // null and keep the legacy skip-on-null shape.
                                let null_else = if is_primitive_java_type(&declared_type) {
                                    String::new()
                                } else {
                                    format!(" else {{ {} = null; }}", var_java)
                                };
                                let line = if declared_type.contains("Map") {
                                    format!("{{ Object _tmp = mapper.{}({}); {} = (_tmp instanceof java.util.Map) ? (java.util.Map<String, Object>) _tmp : null; }}", method_id, args, var_java)
                                } else if rt != declared_type
                                    && matches!(
                                        declared_type.as_str(),
                                        "Long"
                                            | "long"
                                            | "Integer"
                                            | "int"
                                            | "Double"
                                            | "double"
                                            | "Float"
                                            | "float"
                                            | "BigDecimal"
                                    )
                                {
                                    // Issue #156: the mapper scalar arrives as a
                                    // string/number Object; route it through the
                                    // null-preserving _toX helpers instead of
                                    // silently dropping the assignment.
                                    let helper = match declared_type.as_str() {
                                        "Long" | "long" => "_toLong",
                                        "Integer" | "int" => "_toInteger",
                                        "Double" | "double" => "_toDouble",
                                        "Float" | "float" => "_toFloat",
                                        _ => "_toBigDecimal",
                                    };
                                    format!("{{ Object _strResult = mapper.{}({}); if (_strResult != null) {{ {} = {}(_strResult); }}{} }}", method_id, args, var_java, helper, null_else)
                                } else if declared_type == "Long" || declared_type == "long" {
                                    format!("{{ Object _val = mapper.{}({}); if (_val != null) {{ {} = (_val instanceof Number ? ((Number)_val).longValue() : Long.parseLong(String.valueOf(_val))); }}{} }}", method_id, args, var_java, null_else)
                                } else if declared_type == "Integer" || declared_type == "int" {
                                    format!("{{ Object _val = mapper.{}({}); if (_val != null) {{ {} = (_val instanceof Number ? ((Number)_val).intValue() : Integer.parseInt(String.valueOf(_val))); }}{} }}", method_id, args, var_java, null_else)
                                } else if declared_type == "String" {
                                    // Issue #192: String.valueOf(null) yields
                                    // the literal "null" — preserve real NULL.
                                    format!("{{ Object _strResult = mapper.{}({}); {} = (_strResult == null) ? null : String.valueOf(_strResult); }}", method_id, args, var_java)
                                } else if declared_type != "Object" {
                                    format!(
                                        "{{ Object _val = mapper.{}({}); if (_val != null) {{ {} = ({}) _val; }}{} }}",
                                        method_id, args, var_java, declared_type, null_else
                                    )
                                } else {
                                    format!("{} = mapper.{}({});", var_java, method_id, args)
                                };
                                (rt, line, String::new(), false)
                            }
                        }
                    }
                } else {
                    // Multiple INTO targets or qualified names — use Map
                    let row_var = next_select_var_name(proc);
                    let line = format!("Object {}_obj = mapper.{}({}); Map<String, Object> {} = ({}_obj instanceof java.util.Map) ? (java.util.Map<String, Object>) {}_obj : null;", row_var, method_id, args, row_var, row_var, row_var);
                    proc.imports.insert("import java.util.Map;".to_string());
                    ("Map<String, Object>".to_string(), line, row_var, false)
                };

                proc.dml_statements.push(DmlStatement {
                    sql_type: DmlType::Select,
                    method_id: method_id.clone(),
                    sql_text: clean_sql,
                    result_type: Some(result_type),
                    returns_list,
                    ..Default::default()
                });
                push_logic_line(proc, java_line);

                // Extract simple variables from Map result (e.g. SELECT INTO v_product_id, v_qty)
                if !row_var_name.is_empty() && (!var_names.is_empty() || var_names.len() != targets.len()) {
                    push_logic_line(proc, format!("if ({} != null) {{", row_var_name));
                    for var_name in &var_names {
                        let var_java = snake_to_camel(var_name);
                        let (type_str, is_out_param) = resolve_var_type(proc, var_name);
                        let declared_type = type_str.to_string();
                        // Issue #192: extraction routes through the
                        // null-preserving `_toX` helpers — a SQL NULL or
                        // missing column yields Java null, not
                        // BigDecimal.ZERO / 0L / 0.
                        let (extraction, is_set_call) = if is_out_param {
                            let inner = match declared_type.as_str() {
                                "Long" | "long" => format!(".set(_toLong({}.get(\"{}\")))", row_var_name, var_name),
                                "Integer" | "int" => format!(".set(_toInteger({}.get(\"{}\")))", row_var_name, var_name),
                                "String" => format!(".set({}.get(\"{}\") instanceof String ? (String) {}.get(\"{}\") : {}.get(\"{}\") != null ? String.valueOf({}.get(\"{}\")) : null)", row_var_name, var_name, row_var_name, var_name, row_var_name, var_name, row_var_name, var_name),
                                t if t.contains("BigDecimal") => format!(".set(_toBigDecimal({}.get(\"{}\")))", row_var_name, var_name),
                                "Double" | "double" => format!(".set(_toDouble({}.get(\"{}\")))", row_var_name, var_name),
                                "Float" | "float" => format!(".set(_toFloat({}.get(\"{}\")))", row_var_name, var_name),
                                _ => format!(".set({}.get(\"{}\"))", row_var_name, var_name),
                            };
                            (inner, true)
                        } else {
                            row_extraction_expr(&row_var_name, var_name, &declared_type)
                        };
                        if is_set_call {
                            push_logic_line(proc, format!("    {}{};", var_java, extraction));
                        } else if !extraction.is_empty() {
                            push_logic_line(proc, format!("    {} = {};", var_java, extraction));
                        }
                    }

                    // Handle dotted INTO targets like v_result.emp_id → vResult.put("empId", _row.get("empId"))
                    if var_names.len() != targets.len() {
                        for target in targets {
                            if let SelectTarget::Expr(expr, _) = target {
                                if let Some((parent, field)) = extract_dotted_ref_from_expr(expr) {
                                    let parent_java = snake_to_camel(&parent);
                                    let field_java = snake_to_camel(&field);
                                    push_logic_line(
                                        proc,
                                        format!(
                                            "    {}.put(\"{}\", {}.get(\"{}\"));",
                                            parent_java, field_java, row_var_name, field
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    // Issue #192: zero rows must NULL every INTO target —
                    // PL/pgSQL SELECT INTO sets FOUND=false and NULLs the
                    // targets. Primitive-typed targets cannot hold null.
                    push_logic_line(proc, "} else {".to_string());
                    for var_name in &var_names {
                        let (type_str, is_out) = resolve_var_type(proc, var_name);
                        if is_primitive_java_type(type_str) {
                            continue;
                        }
                        let var_java = snake_to_camel(var_name);
                        if is_out {
                            push_logic_line(proc, format!("    {}.set(null);", var_java));
                        } else {
                            push_logic_line(proc, format!("    {} = null;", var_java));
                        }
                    }
                    if var_names.len() != targets.len() {
                        for target in targets {
                            if let SelectTarget::Expr(expr, _) = target {
                                if let Some((parent, field)) = extract_dotted_ref_from_expr(expr) {
                                    push_logic_line(
                                        proc,
                                        format!(
                                            "    {}.put(\"{}\", null);",
                                            snake_to_camel(&parent),
                                            snake_to_camel(&field)
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    push_logic_line(proc, "}".to_string());
                }
            } else {
                proc.dml_statements.push(DmlStatement {
                    sql_type: DmlType::Select,
                    method_id: method_id.clone(),
                    sql_text: sql_text.to_string(),
                    result_type: Some("Map<String, Object>".to_string()),
                    returns_list: true,
                    ..Default::default()
                });
                let var_name = next_result_var_name(proc);
                push_logic_line(
                    proc,
                    format!("List<Map<String, Object>> {} = mapper.{}({});", var_name, method_id, args),
                );
                proc.imports.insert("import java.util.List;".to_string());
                proc.imports.insert("import java.util.Map;".to_string());
            }
            for table_ref in &select_stmt.node.from {
                extract_table_ref(table_ref, proc);
            }
        }
        Statement::Insert(_insert_stmt) => {
            let semantic_key = extract_dml_target_table(statement);
            let method_id = dml_method_name("insert", &proc.proc_name, ctx, semantic_key.as_deref());
            let args = build_mapper_call_args(proc);
            proc.dml_statements.push(DmlStatement {
                sql_type: DmlType::Insert,
                method_id: method_id.clone(),
                sql_text: sql_text.to_string(),
                result_type: None,
                ..Default::default()
            });
            push_logic_line(proc, format!("mapper.{}({});", method_id, args));
        }
        Statement::Update(_update_stmt) => {
            let semantic_key = extract_dml_target_table(statement);
            let method_id = dml_method_name("update", &proc.proc_name, ctx, semantic_key.as_deref());
            let args = build_mapper_call_args(proc);
            proc.dml_statements.push(DmlStatement {
                sql_type: DmlType::Update,
                method_id: method_id.clone(),
                sql_text: sql_text.to_string(),
                result_type: None,
                ..Default::default()
            });
            push_logic_line(proc, format!("mapper.{}({});", method_id, args));
        }
        Statement::Delete(_delete_stmt) => {
            let semantic_key = extract_dml_target_table(statement);
            let method_id = dml_method_name("delete", &proc.proc_name, ctx, semantic_key.as_deref());
            let args = build_mapper_call_args(proc);
            proc.dml_statements.push(DmlStatement {
                sql_type: DmlType::Delete,
                method_id: method_id.clone(),
                sql_text: sql_text.to_string(),
                result_type: None,
                ..Default::default()
            });
            push_logic_line(proc, format!("mapper.{}({});", method_id, args));
        }
        Statement::Merge(_merge_stmt) => {
            // Issue #145 B5b: MERGE 是真实 DML，不能落入 `// SQL:` 注释分支。
            // 按 update 语义发射（openGauss 支持 MERGE INTO），目标表用于方法名消歧。
            let semantic_key = extract_dml_target_table(statement);
            let method_id = dml_method_name("update", &proc.proc_name, ctx, semantic_key.as_deref());
            let args = build_mapper_call_args(proc);
            proc.dml_statements.push(DmlStatement {
                sql_type: DmlType::Update,
                method_id: method_id.clone(),
                sql_text: sql_text.to_string(),
                result_type: None,
                ..Default::default()
            });
            push_logic_line(proc, format!("mapper.{}({});", method_id, args));
        }
        _ => {
            push_logic_line(proc, format!("// SQL: {}", sql_text.replace('\n', " ")));
        }
    }
}

fn infer_arg_type(arg: &str, proc: &ProcedureInfo) -> &'static str {
    let trimmed = arg.trim();
    if trimmed.starts_with('"') || trimmed.starts_with("String.valueOf(") {
        return "String";
    }
    // BigDecimal-producing exprs (`new java.math.BigDecimal(x)`,
    // `BigDecimal.valueOf(x)`, `.longValue()` chains on BigDecimal vars) so a
    // Long target unwraps via `.longValue()` instead of passing BigDecimal raw.
    if trimmed.contains("BigDecimal") || trimmed.contains(".bigDecimalValue(") {
        return "BigDecimal";
    }
    if trimmed.starts_with("Long.parseLong(") || trimmed == "null" {
        return "unknown";
    }
    // Map-index lowering emits `.get(String.valueOf(i))` — a String key can
    // only be Map.get (List.get takes int), so this is an Object-typed read,
    // not the List-element "String" heuristic below.
    if trimmed.contains(".get(String.valueOf(") {
        return "Object";
    }
    // List element access like vAccntIdList.get((int)(i) - 1)
    if trimmed.contains(".get(") && !trimmed.starts_with("AtomicReference") {
        for vtype in proc.local_vars.values() {
            if vtype.starts_with("List<") {
                return "String";
            }
        }
    }
    for (vname, vtype) in &proc.local_vars {
        let camel = crate::naming::snake_to_camel(vname);
        if trimmed == camel {
            return match vtype.as_str() {
                "long" | "Long" => "long",
                "String" => "String",
                t if t.starts_with("AtomicReference") => "AtomicReference",
                t if t.contains("BigDecimal") => "BigDecimal",
                t if t.starts_with("List<") => "String",
                _ => "Object",
            };
        }
    }
    for p in &proc.parameters {
        let camel = crate::naming::snake_to_camel(&p.name);
        if trimmed == camel {
            return match p.java_type.as_str() {
                "long" | "Long" => "long",
                "String" => "String",
                _ => "Object",
            };
        }
    }
    "Object"
}

/// Python `_find_target_proc._compat_score` 对偶：按 (实参类型 → 形参类型)
/// 兼容度给候选重载打分，供同 arity/可容纳 arity 场景择优。
fn overload_compat_score(params: &[crate::types::Parameter], arg_types: &[String]) -> i32 {
    const NUMERIC: &[&str] =
        &["Long", "long", "Integer", "int", "Double", "double", "Float", "float", "BigDecimal", "java.math.BigDecimal"];
    let mut s = 0;
    for (i, a) in arg_types.iter().enumerate() {
        let Some(param) = params.get(i) else { break };
        let pt = param.java_type.as_str();
        let a = a.as_str();
        if a.is_empty() || a == "Object" || pt == "Object" || pt == "void" || pt.contains("Map<") {
            s += 1;
        } else if a == pt {
            s += 2;
        } else if (NUMERIC.contains(&a) && NUMERIC.contains(&pt))
            || (pt == "String" && !a.contains("AtomicReference") && a != "Map<String, Object>")
            || (a.starts_with("AtomicReference") && pt.starts_with("AtomicReference"))
        {
            s += 1;
        }
    }
    s
}

/// Issue #124: statement-position lowering of PL/SQL collection methods.
/// `coll.DELETE(i[,j])`, `EXTEND`, `TRIM`, `LIMIT`, and value-returning
/// pseudo-methods invoked as procedures (result discarded → comment).
fn emit_collection_method_stmt(method: &str, obj: &str, args: &[String], proc: &mut ProcedureInfo) {
    let var = crate::naming::snake_to_camel(obj);
    let deref = proc.parameters.iter().any(|p| p.name.eq_ignore_ascii_case(obj) && p.is_out())
        || proc.out_local_vars.contains_key(&obj.to_lowercase());
    let base = if deref { format!("{}.get()", var) } else { var };
    let idx = |i: usize| args.get(i).map(|s| s.as_str()).unwrap_or("1");
    match method {
        "DELETE" => match args.len() {
            0 => push_logic_line(proc, format!("{}.clear();", base)),
            1 => push_logic_line(proc, format!("{}.remove({} - 1);", base, crate::expr::coll_idx_java(idx(0), proc))),
            // Oracle DELETE(m,n) removes the 1-based inclusive range m..n;
            // subList is 0-based [from, to) → from = m-1, to = n.
            _ => push_logic_line(
                proc,
                format!(
                    "{}.subList({} - 1, {}).clear();",
                    base,
                    crate::expr::coll_idx_java(idx(0), proc),
                    crate::expr::coll_idx_java(idx(1), proc)
                ),
            ),
        },
        "EXTEND" => {
            if args.is_empty() {
                push_logic_line(proc, format!("{}.add(null);", base));
            } else {
                // Oracle EXTEND(n) appends n null elements (review #129 P1-2).
                push_logic_line(
                    proc,
                    format!(
                        "for (int _ext = 0; _ext < {}; _ext++) {{ {}.add(null); }}",
                        crate::expr::coll_idx_java(idx(0), proc),
                        base
                    ),
                );
            }
        }
        "TRIM" => {
            if args.is_empty() {
                push_logic_line(proc, format!("if (!{}.isEmpty()) {{ {}.remove({}.size() - 1); }}", base, base, base));
            } else {
                // Oracle TRIM(n) removes n elements from the end (review #129 P1-2).
                push_logic_line(
                    proc,
                    format!(
                        "for (int _trim = 0; _trim < {} && !{}.isEmpty(); _trim++) {{ {}.remove({}.size() - 1); }}",
                        crate::expr::coll_idx_java(idx(0), proc),
                        base,
                        base,
                        base
                    ),
                );
            }
        }
        "LIMIT" => {
            // Oracle raises if count > limit; keep a comment rather than
            // silently dropping the check.
            push_logic_line(
                proc,
                format!("// coll.LIMIT({}) bounds check omitted (Java List has no fixed limit)", idx(0)),
            );
        }
        // Value-returning pseudo-methods used as statements: result is
        // discarded, so emit the equivalent expression as a comment.
        other => push_logic_line(
            proc,
            format!("// {}.{}({}) evaluated and discarded", obj, other.to_lowercase(), args.join(", ")),
        ),
    }
}

fn process_procedure_call(
    call: &ogsql_parser::ast::plpgsql::PlProcedureCall,
    proc: &mut ProcedureInfo,
    ctx: &mut StatementContext,
) {
    let name_parts: Vec<&str> = call.name.iter().map(|s| s.as_str()).collect();

    let (pkg_hint, func) = if name_parts.len() >= 3 {
        (name_parts[name_parts.len() - 2], name_parts[name_parts.len() - 1])
    } else if name_parts.len() == 2 {
        (name_parts[0], name_parts[1])
    } else if name_parts.len() == 1 {
        (&proc.package[..], name_parts[0])
    } else {
        let full_name = name_parts.join(".");
        push_logic_line(proc, format!("// CALL {}(...)", full_name));
        ctx.unresolved_calls.push(UnresolvedCall {
            caller: format!("{}.{}", proc.package, proc.proc_name),
            callee: full_name.clone(),
            caller_file: proc.source_file.clone(),
            args: String::new(),
            hint: "add the defining SQL file to fluxgauss.yaml sources".to_string(),
            caller_line: 0,
        });
        return;
    };

    let method = java_method_name(func);
    let raw_args: Vec<String> = call.arguments.iter().map(|a| crate::expr::expr_to_java(a, proc)).collect();

    // GaussDB `map_object.ad_item(m, 'k', v)` (issue #167): map-ADT insert —
    // lower to `Map.put` on the `Map<String, Object>` representation instead
    // of a commented-out `// CALL` (the defining package is not in sources).
    if name_parts.len() >= 2
        && name_parts[name_parts.len() - 2].eq_ignore_ascii_case("map_object")
        && func.eq_ignore_ascii_case("ad_item")
        && raw_args.len() >= 3
    {
        // The key must be String for `Map<String, Object>.put` — arg exprs
        // like `row.getOrDefault(...)` render Object. `_strOrNull` keeps
        // SQL NULL → Java null (its marker also triggers helper emission).
        // OUT/INOUT map params render as `<ref>.get()`; strip the `.get()`
        // so `_adItem` sees the AtomicReference and can lazily seed an empty
        // map — a bare `(Map) ref.get()` NPEs on a null referent (#177).
        let mut recv = raw_args[0].trim().to_string();
        if let Some(base) = recv.strip_suffix(".get()") {
            recv = base.trim_end().to_string();
        }
        push_logic_line(proc, format!("_adItem({}, _strOrNull({}), {});", recv, raw_args[1], raw_args[2]));
        return;
    }

    // Issue #124: PL/SQL collection pseudo-method procedure calls on a
    // collection-typed variable — coll.DELETE/EXTEND/TRIM/LIMIT/EXISTS/...
    if name_parts.len() == 2 {
        let meth = name_parts[1].to_uppercase();
        if matches!(
            meth.as_str(),
            "EXISTS" | "DELETE" | "EXTEND" | "TRIM" | "LIMIT" | "NEXT" | "PRIOR" | "COUNT" | "FIRST" | "LAST"
        ) {
            if let Some(t) = crate::expr::resolve_var_java_type(name_parts[0], proc) {
                if t.contains("List") {
                    emit_collection_method_stmt(&meth, name_parts[0], &raw_args, proc);
                    return;
                }
            }
        }
    }

    // Issue #124 P1-3 (review #129): `coll(i) := v` is misparsed by
    // ogsql-parser as ProcedureCall(coll, [i]) + Sql(":= v"). When the callee
    // name resolves to a List-typed variable this is an element write, not a
    // procedure call — stash it for the Sql handler to pair.
    if name_parts.len() == 1 && call.arguments.len() == 1 {
        if let Some(t) = crate::expr::resolve_var_java_type(name_parts[0], proc) {
            if t.contains("List") {
                let var = snake_to_camel(name_parts[0]);
                let deref = proc.parameters.iter().any(|p| p.name.eq_ignore_ascii_case(name_parts[0]) && p.is_out())
                    || proc.out_local_vars.contains_key(&name_parts[0].to_lowercase());
                let base = if deref { format!("{}.get()", var) } else { var };
                let idx = crate::expr::expr_to_java(&call.arguments[0], proc);
                let elem = t
                    .strip_prefix("java.util.List<")
                    .or_else(|| t.strip_prefix("List<"))
                    .and_then(|s| s.strip_suffix('>'))
                    .map(|s| s.to_string());
                ctx.pending_coll_elem_assign = Some((base, idx, elem));
                return;
            }
        }
    }

    // RAISE_APPLICATION_ERROR(code, msg) is parsed as a procedure call, not RAISE.
    if func.eq_ignore_ascii_case("raise_application_error") {
        let msg = raw_args
            .get(1)
            .cloned()
            .unwrap_or_else(|| raw_args.first().cloned().unwrap_or_else(|| "\"RAISE_APPLICATION_ERROR\"".to_string()));
        push_logic_line(proc, format!("throw new BusinessException({});", msg));
        return;
    }

    // Try to resolve package from the hint
    let mut matched_pkg = resolve_package_name(pkg_hint, ctx.summaries);

    if name_parts.len() == 1
        && (matched_pkg.is_none()
            || matched_pkg.as_ref().map(|p| p.to_lowercase()) == Some(proc.package.to_lowercase()))
    {
        let found_in_current = ctx
            .summaries
            .get(&proc.package)
            .or_else(|| {
                let proc_pkg_lower = proc.package.to_lowercase();
                ctx.summaries.iter().find(|(k, _)| k.to_lowercase() == proc_pkg_lower).map(|(_, v)| v)
            })
            .map(|s| s.find_procedure(func).is_some())
            .unwrap_or(false);

        if !found_in_current {
            for (pkg_name, summary) in ctx.summaries.iter() {
                if summary.find_procedure(func).is_some() {
                    matched_pkg = Some(pkg_name.clone());
                    break;
                }
            }
        }
    }

    if let Some(ref matched_pkg_name) = matched_pkg {
        let svc_name = format!("{}Service", {
            let cn = package_to_classname(matched_pkg_name);
            let mut c = cn.chars();
            match c.next() {
                Some(f) => f.to_ascii_lowercase().to_string() + c.as_str(),
                None => String::new(),
            }
        });

        let is_self_call = matched_pkg_name.to_lowercase() == proc.package.to_lowercase();

        // Look up target procedure for type coercion
        let target_summary = ctx.summaries.get(matched_pkg_name).or_else(|| {
            let lower = matched_pkg_name.to_lowercase();
            ctx.summaries.iter().find(|(k, _)| k.to_lowercase() == lower).map(|(_, v)| v)
        });
        // Issue #136-C: packages may declare same-name overloads — pick the
        // signature whose arity best fits this call site (exact match first,
        // then smallest arity >= args so DEFAULT params can be padded, else
        // the widest). `find_procedure` alone returns the first declaration,
        // which can have fewer params than the call provides and silently
        // skips per-arg OUT/IN-OUT unwrapping for the tail arguments.
        // Python `_find_target_proc` 对偶：实参类型 → 形参类型兼容度评分优先
        // （verify16 inst_log：8 实参调用在 9 参 VARCHAR_TABLE 与 10 参
        // VARCHAR2+DEFAULT 重载间，裸 arity 挑选会命中 Map 形参重载，
        // String 实参无法转换）。
        let target_proc = target_summary.and_then(|s| {
            let mut matches: Vec<&crate::types::ProcedureSummary> =
                s.procedures.iter().filter(|p| p.proc_name.eq_ignore_ascii_case(func)).collect();
            matches.sort_by_key(|p| p.parameters.len());
            let arg_types: Vec<String> = raw_args
                .iter()
                .map(|a| match infer_arg_type(a, proc) {
                    "unknown" => "Object".to_string(),
                    other => other.to_string(),
                })
                .collect();
            let score = |p: &crate::types::ProcedureSummary| overload_compat_score(&p.parameters, &arg_types);
            let by_score_then_len = |a: &&crate::types::ProcedureSummary, b: &&crate::types::ProcedureSummary| {
                score(b).cmp(&score(a)).then(a.parameters.len().cmp(&b.parameters.len()))
            };
            if !arg_types.is_empty() {
                let mut fits: Vec<&crate::types::ProcedureSummary> =
                    matches.iter().filter(|p| p.parameters.len() >= raw_args.len()).copied().collect();
                if !fits.is_empty() {
                    fits.sort_by(by_score_then_len);
                    if score(fits[0]) > 0 {
                        return Some(fits[0]);
                    }
                }
            }
            let mut exact: Vec<&crate::types::ProcedureSummary> =
                matches.iter().filter(|p| p.parameters.len() == raw_args.len()).copied().collect();
            if !exact.is_empty() {
                if exact.len() > 1 && !arg_types.is_empty() {
                    exact.sort_by_key(|p| std::cmp::Reverse(score(p)));
                }
                return Some(exact[0]);
            }
            let mut fits: Vec<&crate::types::ProcedureSummary> =
                matches.iter().filter(|p| p.parameters.len() >= raw_args.len()).copied().collect();
            if fits.is_empty() {
                return matches.last().copied();
            }
            if arg_types.is_empty() {
                fits.sort_by_key(|p| p.parameters.len());
            } else {
                fits.sort_by(by_score_then_len);
            }
            Some(fits[0])
        });

        // Issue #136 batch-4: more call-site args than the widest candidate
        // signature means no overload can accept them — emitting anyway
        // produces "required N found M". Keep the failure visible as a
        // commented CALL + unresolved-call record instead of broken Java.
        if let Some(tp) = &target_proc {
            if raw_args.len() > tp.parameters.len() {
                let args_dbg = raw_args.join(", ");
                push_logic_line(
                    proc,
                    format!(
                        "// CALL {}.{}({}) — arity {} exceeds callee params {}",
                        matched_pkg_name,
                        method,
                        args_dbg,
                        raw_args.len(),
                        tp.parameters.len()
                    ),
                );
                ctx.unresolved_calls.push(UnresolvedCall {
                    caller: format!("{}.{}", proc.package, proc.proc_name),
                    callee: format!("{}.{}", matched_pkg_name, func),
                    caller_file: proc.source_file.clone(),
                    args: args_dbg,
                    hint: "call arity exceeds all candidate signatures".to_string(),
                    caller_line: 0,
                });
                return;
            }
        }

        // Positions of callee params that occupy a Java signature slot —
        // refcursor OUT params are dropped by build_service_method, so both
        // the param and its positional call-site arg are skipped (otherwise
        // the call has one arg too many: "required N found N+1").
        let emitted_positions: Vec<usize> = target_proc
            .as_ref()
            .map(|tp| {
                tp.parameters.iter().enumerate().filter(|(_, p)| !p.dropped_from_signature()).map(|(i, _)| i).collect()
            })
            .unwrap_or_default();

        let mut args: Vec<String> = Vec::new();
        if let Some(tp) = &target_proc {
            for &pos in &emitted_positions {
                let param = &tp.parameters[pos];
                match raw_args.get(pos) {
                    Some(raw) => {
                        let mut arg = strip_out_param_get(raw, proc);
                        let target_type = &param.java_type;
                        if param.is_out() {
                            let arg_trimmed = arg.trim();
                            if !arg_trimmed.contains('.') && !arg_trimmed.contains('(') {
                                for vname in proc.local_vars.keys() {
                                    let vname_camel = crate::naming::snake_to_camel(vname);
                                    if vname_camel == arg_trimmed {
                                        proc.out_local_vars.insert(vname.to_lowercase(), target_type.clone());
                                        break;
                                    }
                                }
                                // Issue #144 batch4b: the carrier inner type
                                // is only final after ALL calls are
                                // processed ("last promotion wins"), so the
                                // AR<T> mismatch fix runs as a post-pass
                                // (`analyze::fix_call_arg_carriers`) over the
                                // emitted lines — not here.
                            }
                        } else {
                            let arg_trimmed = arg.trim();
                            let is_atomic_ref = proc
                                .out_local_vars
                                .keys()
                                .any(|vname| crate::naming::snake_to_camel(vname) == arg_trimmed)
                                || proc
                                    .parameters
                                    .iter()
                                    .any(|p| p.is_out() && crate::naming::snake_to_camel(&p.name) == arg_trimmed);
                            if is_atomic_ref && !arg_trimmed.contains('.') && !arg_trimmed.contains('(') {
                                arg = format!("{}.get()", arg_trimmed);
                            }
                            let arg_type_inferred = infer_arg_type(&arg, proc);
                            let target_is_long = target_type == "long" || target_type == "Long";
                            let target_is_int = target_type == "int" || target_type == "Integer";
                            let target_is_string = target_type == "String";
                            let arg_has_get = arg.contains(".get(");
                            if is_nullish_java_expr(&arg) && target_is_long {
                                arg = "0L".to_string();
                            } else if is_nullish_java_expr(&arg) && target_is_int {
                                arg = "0".to_string();
                            } else if target_is_string
                                && (arg_type_inferred == "long"
                                    || arg_type_inferred == "Object"
                                    || arg_type_inferred == "BigDecimal")
                                && !is_nullish_java_expr(&arg)
                            {
                                arg = format!("String.valueOf({})", arg);
                            } else if target_is_long && arg_type_inferred == "String" && !is_nullish_java_expr(&arg) {
                                arg = format!("_toLong({})", arg);
                            } else if target_is_long && arg_type_inferred == "BigDecimal" {
                                arg = format!("({}).longValue()", arg);
                            } else if target_type == "Long"
                                && (arg.trim().chars().all(|c| c.is_ascii_digit()) || arg_type_inferred == "long")
                            {
                                // int/long literals and primitive vars cannot
                                // widen+box to Long in one step — box explicitly.
                                arg = format!("Long.valueOf({})", arg);
                            } else if target_is_long && arg_type_inferred == "Object" && !arg_has_get {
                                arg = format!("_toLong({})", arg);
                            } else if target_is_int && arg_has_get {
                                arg = format!("((Number) {}).intValue()", arg);
                            } else if target_is_long && arg_has_get {
                                arg = format!("((Number) {}).longValue()", arg);
                            } else if target_type.contains("Map<")
                                && arg_type_inferred == "Object"
                                && (!arg.trim().contains('.') || arg.contains(".get(String.valueOf("))
                                && !arg.contains("Map<")
                            {
                                // Review #129: record-typed (Map) params fed
                                // by Object-typed vars need an explicit cast.
                                // `.get(...)` map-index reads (numtabletype
                                // lowering) also yield Object → same cast.
                                arg = format!("((Map<String, Object>) {})", arg);
                            }
                        }
                        args.push(arg);
                    }
                    None => {
                        // Pad a missing trailing param (DEFAULT semantics) —
                        // `default_padding_for_param` renders explicit DEFAULT
                        // literals (`DEFAULT '2'` → `"2"`) like Python
                        // `_param_default_java`.
                        let param = &tp.parameters[pos];
                        args.push(crate::expr::default_padding_for_param(param));
                    }
                }
            }
        } else {
            args = raw_args.iter().map(|raw| strip_out_param_get(raw, proc)).collect();
        }

        // When target procedure info is not available (cross-package call to framework service),
        // unwrap AtomicReference OUT params since the callee likely expects plain types.
        if target_proc.is_none() {
            args = args
                .iter()
                .enumerate()
                .map(|(i, arg)| {
                    let arg_trimmed = arg.trim();
                    if i < raw_args.len() {
                        let raw = raw_args[i].trim();
                        let is_promoted =
                            proc.out_local_vars.keys().any(|vname| crate::naming::snake_to_camel(vname) == raw);
                        let is_out =
                            proc.parameters.iter().any(|p| p.is_out() && crate::naming::snake_to_camel(&p.name) == raw);
                        if (is_promoted || is_out) && !arg_trimmed.contains('.') && !arg_trimmed.contains('(') {
                            return format!("{}.get()", arg_trimmed);
                        }
                    }
                    arg.clone()
                })
                .collect();
        }

        let args_java = args.join(", ");

        if is_self_call {
            let found = ctx
                .summaries
                .get(&proc.package)
                .or_else(|| {
                    let proc_pkg_lower = proc.package.to_lowercase();
                    ctx.summaries.iter().find(|(k, _)| k.to_lowercase() == proc_pkg_lower).map(|(_, v)| v)
                })
                .map(|s| s.find_procedure(func).is_some())
                .unwrap_or(true);
            if found {
                push_logic_line(proc, format!("this.{}({});", method, args_java));
            } else {
                push_logic_line(
                    proc,
                    format!("// CALL {}({}) — procedure not found in current package", method, args_java),
                );
                ctx.unresolved_calls.push(UnresolvedCall {
                    caller: format!("{}.{}", proc.package, proc.proc_name),
                    callee: format!("{}.{}", proc.package, func),
                    caller_file: proc.source_file.clone(),
                    args: args_java.clone(),
                    hint: "procedure not found in package".to_string(),
                    caller_line: 0,
                });
            }
        } else {
            proc.service_calls.push(ServiceCall {
                service_name: svc_name.clone(),
                method_name: method.clone(),
                args: Vec::new(),
                package_name: matched_pkg_name.clone(),
            });
            push_logic_line(proc, format!("{}.{}({});", svc_name, method, args_java));
        }
    } else {
        let args_fallback: Vec<String> = call.arguments.iter().map(|a| crate::expr::expr_to_java(a, proc)).collect();
        let full_name = name_parts.join(".");
        push_logic_line(proc, format!("// CALL {}({})", full_name, args_fallback.join(", ")));
        ctx.unresolved_calls.push(UnresolvedCall {
            caller: format!("{}.{}", proc.package, proc.proc_name),
            callee: full_name.clone(),
            caller_file: proc.source_file.clone(),
            args: args_fallback.join(", "),
            hint: "add the defining SQL file to fluxgauss.yaml sources".to_string(),
            caller_line: 0,
        });
    }
}

fn try_resolve_perform_call(
    expr: &ogsql_parser::ast::Expr,
    proc: &mut ProcedureInfo,
    ctx: &mut StatementContext,
) -> bool {
    use ogsql_parser::ast::Expr;
    match expr {
        Expr::FunctionCall { name, args, .. } => {
            let name_parts: Vec<&str> = name.iter().map(|s| s.as_str()).collect();
            let (pkg, func_name) = if name_parts.len() >= 3 {
                (name_parts[name_parts.len() - 2], name_parts[name_parts.len() - 1])
            } else if name_parts.len() == 2 {
                (name_parts[0], name_parts[1])
            } else {
                return false;
            };

            let method = java_method_name(func_name);
            let args: Vec<String> = args
                .iter()
                .map(|a| {
                    let java = crate::expr::expr_to_java(a, proc);
                    strip_out_param_get(&java, proc)
                })
                .collect();
            let args_java = args.join(", ");

            if let Some(matched_pkg) = resolve_package_name(pkg, ctx.summaries) {
                let pkg_lower = matched_pkg.to_lowercase();
                let is_system_pkg =
                    ["dbms_output", "dbms_random", "dbms_lob", "dbe_output", "utl_file", "dbms_sql", "dbms_job"]
                        .iter()
                        .any(|sp| pkg_lower.starts_with(sp));
                let is_dbe_scheduler = pkg_lower.starts_with("dbe_scheduler");
                if is_system_pkg {
                    push_logic_line(proc, format!("// {}.{}({}) — system package stub", pkg, func_name, args_java));
                    return true;
                }
                if is_dbe_scheduler {
                    let func_lower = func_name.to_lowercase();
                    if func_lower == "create_job" || func_lower == "enable" {
                        push_logic_line(proc, format!("// DBE_SCHEDULER.{} — scheduler job action", func_name));
                    } else {
                        push_logic_line(proc, format!("// DBE_SCHEDULER.{}({})", func_name, args_java));
                    }
                    return true;
                }
                let svc_name = format!("{}Service", {
                    let cn = package_to_classname(&matched_pkg);
                    let mut c = cn.chars();
                    match c.next() {
                        Some(f) => f.to_ascii_lowercase().to_string() + c.as_str(),
                        None => String::new(),
                    }
                });

                let is_self_call = matched_pkg.to_lowercase() == proc.package.to_lowercase();

                if is_self_call {
                    push_logic_line(proc, format!("this.{}({});", method, args_java));
                } else {
                    proc.service_calls.push(ServiceCall {
                        service_name: svc_name.clone(),
                        method_name: method.clone(),
                        args: Vec::new(),
                        package_name: matched_pkg,
                    });
                    push_logic_line(proc, format!("{}.{}({});", svc_name, method, args_java));
                }
                return true;
            }
            false
        }
        _ => false,
    }
}

fn is_primitive_selector(sel: &str, proc: &ProcedureInfo) -> bool {
    let sel_var = sel.trim();
    let primitive_types: &[&str] = &["int", "long", "double", "float", "short", "byte", "char", "boolean"];
    if let Some(ty) = proc.local_vars.get(&sel_var.to_lowercase()) {
        return primitive_types.contains(&ty.as_str());
    }
    for p in &proc.parameters {
        let name = crate::naming::snake_to_camel(&p.name);
        if name == sel_var {
            let prim: &str = match p.java_type.as_str() {
                "Integer" => "int",
                "Long" => "long",
                "Double" => "double",
                "Float" => "float",
                "Short" => "short",
                "Byte" => "byte",
                "Character" => "char",
                "Boolean" => "boolean",
                other => other,
            };
            return primitive_types.contains(&prim);
        }
    }
    false
}

fn process_forall_stmt(
    forall: &ogsql_parser::ast::plpgsql::PlForAllStmt,
    proc: &mut ProcedureInfo,
    ctx: &mut StatementContext,
) {
    let index_var = &forall.variable; // e.g., "i"
    let bounds_str = forall.bounds.trim();
    let dml_sql = forall.body.trim();

    if bounds_str.is_empty() {
        push_logic_line(proc, "// TODO: FORALL — empty bounds".into());
        return;
    }
    if dml_sql.is_empty() {
        push_logic_line(proc, "// TODO: FORALL — empty body".into());
        return;
    }

    // Detect DML type
    let dml_re = Regex::new(r"(?i)^\s*(INSERT|UPDATE|DELETE)\b").unwrap();
    let dml_cap = match dml_re.captures(dml_sql) {
        Some(c) => c,
        None => {
            push_logic_line(proc, format!("// TODO: FORALL — unparseable DML: {}", dml_sql));
            return;
        }
    };
    let dml_type_str = dml_cap.get(1).unwrap().as_str().to_lowercase();

    // Parse bounds: strip "IN " prefix
    let bounds_trimmed = bounds_str.trim();
    let bounds_no_in =
        if bounds_trimmed.to_uppercase().starts_with("IN ") { &bounds_trimmed[3..] } else { bounds_trimmed };
    let bounds_no_in = bounds_no_in.trim();

    // Range patterns: 1..v_arr.COUNT or 1..v_count or just var
    let range_count_re = Regex::new(r"(?i)^(\d+)\s*\.\.\s*(\w[\w.]*)\.\s*COUNT\s*$").unwrap();
    let range_simple_re = Regex::new(r"^(\w+)\s*\.\.\s*(\w+)$").unwrap();

    let loop_start;
    let is_array_count_range;
    let _primary_arr_java;
    if let Some(caps) = range_count_re.captures(bounds_no_in) {
        let low = &caps[1];
        let arr_var = caps[2].trim();
        let arr_java = snake_to_camel(arr_var.split('.').next().unwrap_or(""));
        loop_start = format!("for (int {index_var} = {low}; {index_var} <= {arr_java}.size(); {index_var}++)");
        is_array_count_range = true;
        _primary_arr_java = arr_java;
    } else if let Some(caps) = range_simple_re.captures(bounds_no_in) {
        let low = &caps[1];
        let high = &caps[2];
        let high_java = snake_to_camel(high);
        loop_start = format!("for (int {index_var} = {low}; {index_var} <= {high_java}; {index_var}++)");
        is_array_count_range = false;
        _primary_arr_java = String::new();
    } else {
        let var_java = snake_to_camel(bounds_no_in);
        loop_start = format!("for (int {index_var} = 1; {index_var} <= {var_java}; {index_var}++)");
        is_array_count_range = false;
        _primary_arr_java = String::new();
    };

    // Find array references: p_array(i), p_ids(i)
    let array_ref_re = Regex::new(&format!(r"(?i)(\w+)\s*\(\s*{}\s*\)", regex::escape(index_var))).unwrap();
    let array_names: Vec<String> = array_ref_re.captures_iter(dml_sql).map(|c| c[1].to_string()).collect();
    let mut seen_arrays: std::collections::HashSet<String> = std::collections::HashSet::new();
    for an in &array_names {
        seen_arrays.insert(an.to_lowercase());
    }

    // Determine if batch is possible: range is 1..arr.COUNT with at least one array ref
    let can_batch = is_array_count_range && !array_names.is_empty();

    // Build extra_params for array element types (unwraps List<T> → T)
    let mut extra_params: Vec<(String, String)> = Vec::new();
    let mut forall_batch_arrays: HashMap<String, String> = HashMap::new();

    for arr_name in &array_names {
        let arr_lower = arr_name.to_lowercase();
        if arr_lower == index_var.to_lowercase() || !seen_arrays.contains(&arr_lower) {
            continue;
        }
        let arr_java = snake_to_camel(arr_name);
        let arr_type = proc.local_vars.get(&arr_name.to_lowercase()).map(|s| s.as_str()).unwrap_or("Object");
        // Extract element type from List<T>
        let elem_type_re: &Regex = &ELEM_LIST_TYPE_RE;
        if let Some(et_caps) = elem_type_re.captures(arr_type) {
            let elem_type = et_caps.get(1).unwrap().as_str().to_string();
            extra_params.push((arr_java.clone(), elem_type.clone()));
            if can_batch {
                forall_batch_arrays.insert(arr_java, elem_type);
            }
        } else {
            extra_params.push((arr_java.clone(), arr_type.to_string()));
        }
    }

    // Rewrite SQL: replace p_array(i) → #{pArray} (for per-row) or #{item.pArray} (for batch)
    let mut mybatis_sql = dml_sql.to_string();
    let array_replace_re = Regex::new(&format!(r"(?i)(\w+)\s*\(\s*{}\s*\)", regex::escape(index_var))).unwrap();
    if can_batch {
        mybatis_sql = array_replace_re
            .replace_all(&mybatis_sql, |caps: &regex::Captures| {
                let arr_java = snake_to_camel(&caps[1]);
                format!("#{{item.{}}}", arr_java)
            })
            .to_string();
    } else {
        mybatis_sql = array_replace_re
            .replace_all(&mybatis_sql, |caps: &regex::Captures| {
                let arr_java = snake_to_camel(&caps[1]);
                format!("#{{{}}}", arr_java)
            })
            .to_string();
    }

    // Detect standalone index reference (e.g., "|| i")
    let standalone_index_re =
        Regex::new(&format!(r"(?i)[^(\w]{}[^)\w]|\b{}\b", regex::escape(index_var), regex::escape(index_var))).unwrap();
    // Check if standalone index is used (not inside array subscript)
    let text_without_subscripts = array_replace_re.replace_all(dml_sql, "?").to_string();
    let has_standalone_index = standalone_index_re.is_match(&text_without_subscripts);

    // Add index var as extra param if used standalone
    let index_var_java = format!("_{}", index_var);
    if has_standalone_index {
        extra_params.push((index_var_java.clone(), "Integer".to_string()));
    }

    // Build mapper method name
    let mapper_method = dml_method_name(&dml_type_str, &proc.proc_name, ctx, None);

    let dml_type = match dml_type_str.as_str() {
        "insert" => DmlType::Insert,
        "update" => DmlType::Update,
        "delete" => DmlType::Delete,
        _ => {
            push_logic_line(proc, format!("// TODO: FORALL — unsupported DML type: {}", dml_type_str));
            return;
        }
    };

    // Build call args for the mapper method
    let mut call_args: Vec<String> = Vec::new();
    let mut seen_args: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Local vars referenced in SQL (excluding subscript vars which are already handled)
    let clean_sql = array_replace_re.replace_all(dml_sql, "?").to_string();
    let ident_re = Regex::new(r"\b([a-zA-Z_]\w*)\b").unwrap();
    for caps in ident_re.captures_iter(&clean_sql) {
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
                | "returning"
        ) {
            continue;
        }
        let jn = snake_to_camel(word);
        let jn_lower = jn.to_lowercase();
        if seen_args.contains(&jn_lower) || seen_arrays.contains(&jn_lower) {
            continue;
        }
        if let Some(_var_type) = proc.local_vars.get(&word.to_lowercase()) {
            seen_args.insert(jn_lower.clone());
            // If this is an array ref var, use .get() access
            let is_array_param = array_names.iter().any(|an| an.to_lowercase() == lower);
            if is_array_param {
                call_args.push(format!("{}.get({} - 1)", jn, crate::expr::coll_idx_java(index_var, proc)));
            } else {
                call_args.push(jn);
            }
        }
    }

    // Procedure parameters
    for p in &proc.parameters {
        if p.is_out() {
            continue;
        }
        let pj = snake_to_camel(&p.name);
        let pj_lower = pj.to_lowercase();
        if seen_args.contains(&pj_lower) || seen_arrays.contains(&pj_lower) {
            continue;
        }
        seen_args.insert(pj_lower);
        // Check if this param is an array ref in the FORALL
        let is_array_param = array_names.iter().any(|an| an.to_lowercase() == p.name.to_lowercase());
        if is_array_param {
            call_args.push(format!("{}.get({} - 1)", pj, crate::expr::coll_idx_java(index_var, proc)));
        } else {
            call_args.push(pj);
        }
    }

    let args_str = call_args.join(", ");

    proc.dml_statements.push(DmlStatement {
        sql_type: dml_type,
        method_id: mapper_method.clone(),
        sql_text: mybatis_sql,
        result_type: None,
        returns_list: false,
        extra_params,
        is_forall_batch: can_batch,
        forall_batch_list_var: "item".to_string(),
        forall_batch_arrays,
        ..Default::default()
    });

    // Generate Java code
    if can_batch {
        // Batch mode: build list of Maps and pass to mapper once
        push_logic_line(
            proc,
            format!(
                "java.util.List<java.util.Map<String, Object>> _batch_{} = new java.util.ArrayList<>();",
                mapper_method
            ),
        );
        push_logic_line(proc, format!("for (int _bi = 0; _bi < {}; _bi++) {{", _primary_arr_java));
        push_logic_line(proc, "    java.util.Map<String, Object> _brow = new java.util.LinkedHashMap<>();".into());
        for arr_name in &array_names {
            let arr_lower = arr_name.to_lowercase();
            if arr_lower == index_var.to_lowercase() {
                continue;
            }
            let arr_java = snake_to_camel(arr_name);
            push_logic_line(proc, format!("    _brow.put(\"{}\", {}.get(_bi));", arr_java, arr_java));
        }
        if has_standalone_index {
            push_logic_line(proc, format!("    _brow.put(\"{}\", _bi + 1);", index_var_java));
        }
        push_logic_line(proc, format!("    _batch_{}.add(_brow);", mapper_method));
        push_logic_line(proc, "}".to_string());
        push_logic_line(proc, format!("__ROWCOUNT__ += mapper.{}(_batch_{});", mapper_method, mapper_method));
    } else {
        // Per-row loop
        push_logic_line(proc, format!("{} {{", loop_start));
        push_logic_line(proc, format!("    __ROWCOUNT__ += mapper.{}({});", mapper_method, args_str));
        push_logic_line(proc, "}".to_string());
    }
    proc.imports.insert("import java.util.Map;".to_string());
    proc.imports.insert("import java.util.ArrayList;".to_string());
    proc.imports.insert("import java.util.List;".to_string());

    // Track table references
    for table_match in
        Regex::new(r"(?i)\b(?:INSERT\s+INTO|UPDATE|DELETE\s+FROM|DELETE)\s+(\w+)").unwrap().captures_iter(dml_sql)
    {
        if let Some(table_name) = table_match.get(1) {
            proc.table_refs.insert(table_name.as_str().to_string());
        }
    }
}

fn get_stmt_line(stmt: &ogsql_parser::ast::plpgsql::PlStatement, stmt_idx: usize, stmt_lines: &[u32]) -> u32 {
    use ogsql_parser::ast::plpgsql::PlStatement;
    let ast_line = match stmt {
        PlStatement::Block(b) => b.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::If(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::Case(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::Loop(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::While(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::For(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::ForEach(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::ReturnQuery(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::Raise(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::Execute(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::Perform { span, .. } => span.as_ref().map(|s| s.start.line as u32),
        PlStatement::Open(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::Fetch(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::GetDiagnostics(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::ProcedureCall(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::SqlStatement { span, .. } => span.as_ref().map(|s| s.start.line as u32),
        PlStatement::ForAll(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::VariableSet(s) => s.span.as_ref().map(|s| s.start.line as u32),
        PlStatement::VariableReset(s) => s.span.as_ref().map(|s| s.start.line as u32),
        _ => None,
    };
    if let Some(line) = ast_line {
        if line > 0 {
            return line;
        }
    }
    if stmt_idx < stmt_lines.len() && stmt_lines[stmt_idx] > 0 {
        return stmt_lines[stmt_idx];
    }
    0
}

pub fn process_statement(
    stmt: &ogsql_parser::ast::plpgsql::PlStatement,
    proc: &mut ProcedureInfo,
    ctx: &mut StatementContext,
) -> Result<(), ConversionError> {
    use ogsql_parser::ast::plpgsql::PlStatement;

    // Issue #124 P1-3 (review #129): a pending collection-element write stashed
    // by process_procedure_call must be paired with the immediately following
    // `Sql(":= v")`. If the next statement is anything else, the parser split
    // did not happen as expected — emit a fallback comment, never drop silently.
    if ctx.pending_coll_elem_assign.is_some()
        && !matches!(
            stmt,
            PlStatement::Sql(t)
                if t.trim_start().starts_with(":=") || t.trim_start().starts_with('.')
        )
    {
        let (base, idx, _) = ctx.pending_coll_elem_assign.take().unwrap();
        push_logic_line(proc, format!("// {}({}) — collection element assignment without := value", base, idx));
    }

    if ctx.debug && !matches!(stmt, PlStatement::Null) {
        let stmt_line = get_stmt_line(stmt, ctx.current_stmt_idx, &ctx.stmt_lines);
        if stmt_line > 0 && !proc.source_path.is_empty() {
            let debug_comment = crate::debug::format_debug_comment(&proc.source_path, stmt_line, 100);
            proc.java_logic_lines.push(debug_comment);
        }
    }

    match stmt {
        PlStatement::Assignment { target, expression } => {
            if let Some(var_name) = extract_assignment_target_name(target) {
                // Issue #144 batch4d (Python `sql_expr_vars` 对偶): 字面量赋值
                // 记录 SQL 片段供 concat 内联；非字面量赋值清除（最新赋值生效）。
                use ogsql_parser::ast::{Expr as _AExpr, Literal as _ALit};
                match expression {
                    _AExpr::Literal(_ALit::String(s)) => {
                        let key = var_name.to_lowercase();
                        // 空串字面量不内联 —— Python 侧 `''` 赋值后 concat 仍发
                        // `${var}` 参数（`issue_144_mapper_arg_fields` golden 口径）。
                        if s.is_empty() {
                            proc.sql_expr_vars.remove(&key);
                            proc.sql_expr_vars_str.remove(&key);
                        } else {
                            // Issue #155: 存字面量**内容**（` AND usage = 'T'`），
                            // concat 内联时原样拼接——此前再包一层引号并转义
                            // 产生 `' AND usage = ''T'''` 非法字面量残片。
                            // Issue #155 r4: 记入 sql_expr_vars_str —— 值位置
                            // 内联时按需补引号（emit_concat_var）。
                            proc.sql_expr_vars.insert(key.clone(), s.clone());
                            proc.sql_expr_vars_str.insert(key);
                        }
                    }
                    _AExpr::Literal(_ALit::Integer(n)) => {
                        proc.sql_expr_vars.insert(var_name.to_lowercase(), n.to_string());
                        proc.sql_expr_vars_str.remove(&var_name.to_lowercase());
                    }
                    _AExpr::Literal(_ALit::Float(f)) => {
                        proc.sql_expr_vars.insert(var_name.to_lowercase(), f.clone());
                        proc.sql_expr_vars_str.remove(&var_name.to_lowercase());
                    }
                    _ => {
                        proc.sql_expr_vars.remove(&var_name.to_lowercase());
                        proc.sql_expr_vars_str.remove(&var_name.to_lowercase());
                    }
                }
                // Issue #155: `v_sql := REPLACE(v_sql, ':token', expr)` ——
                // 动态 SQL 模板占位符运行时替换，改写已存模板。
                apply_dynamic_sql_replace(&var_name, expression, proc);
                // Track package variable writes for de-facto constant detection
                let var_base = var_name.split('.').next().unwrap_or(&var_name);
                if proc.package_vars.contains_key(var_base) {
                    proc.written_package_vars.insert(var_base.to_string());
                }
                if let Some((sql_template, concat_vars)) = flatten_concat(expression, proc) {
                    let lower = sql_template.trim().to_lowercase();
                    let sql_verbs = [
                        "select",
                        "insert",
                        "update",
                        "delete",
                        "truncate",
                        "alter",
                        "drop",
                        "create",
                        "merge",
                        "savepoint",
                        "rollback",
                    ];
                    if sql_verbs.iter().any(|v| lower.starts_with(v)) {
                        proc.dynamic_sql_templates.insert(var_name.clone(), (sql_template, concat_vars));
                    }
                }
                if let Some((target_name, sql_fragment, clause_type)) =
                    detect_sql_concat_append(&var_name, expression, proc)
                {
                    // Issue #144 batch2b: 循环记录字段片段不外拖（值占位符已覆盖）
                    if !frag_refs_loop_record(&sql_fragment, proc) {
                        let chain = proc.sql_concat_chain.entry(target_name).or_default();
                        let already_exists = chain.iter().any(|(_, f, _)| f == &sql_fragment);
                        if !already_exists {
                            chain.push(("true".to_string(), sql_fragment, clause_type));
                        }
                    }
                }
            }
            let line = crate::expr::assignment_to_java(target, expression, proc);
            push_logic_line(proc, line);
            Ok(())
        }
        PlStatement::Return { expression } => {
            if let Some(expr) = expression {
                let mut val = crate::expr::expr_to_java(expr, proc);
                // M5 (#114 review): a promoted local var (AtomicReference) returned
                // bare fails javac — deref to the value first.
                val = crate::expr::maybe_deref_promoted(&val, proc);
                // service.rs promotes an "Object" function return to
                // Map<String, Object> when the body uses map-style access —
                // mirror that here so `return <Object var>;` gets the cast.
                // 自定义集合/记录返回类型先按 custom_types 解析（与
                // service.rs ret_type 对偶），否则 varchar_table 返回被
                // 误铸为 Map 与 List 返回签名冲突。
                let custom_rt = proc.return_type.as_ref().and_then(|rt| {
                    crate::extract::find_custom_type(&proc.custom_types, rt)
                        .or_else(|| crate::extract::find_custom_type(&proc.custom_types, rt.to_lowercase().as_str()))
                        .map(|ct| {
                            if ct.is_record {
                                "Map<String, Object>".to_string()
                            } else if let Some(elem) = &ct.elem_java_type {
                                format!("java.util.List<{}>", elem)
                            } else {
                                "java.util.List<Object>".to_string()
                            }
                        })
                });
                let rt_is_object = proc.return_type.as_deref() == Some("Object");
                let effective_rt = custom_rt.or_else(|| proc.return_type.clone()).or_else(|| {
                    if proc.is_function {
                        let logic_text = proc.java_logic_lines.join(" ");
                        if logic_text.contains(".put(")
                            || logic_text.contains(".getOrDefault(")
                            || logic_text.contains(".get(\"")
                        {
                            return Some("Map<String, Object>".to_string());
                        }
                    }
                    None
                });
                let effective_rt = if rt_is_object {
                    let logic_text = proc.java_logic_lines.join(" ");
                    if logic_text.contains(".put(")
                        || logic_text.contains(".getOrDefault(")
                        || logic_text.contains(".get(\"")
                    {
                        Some("Map<String, Object>".to_string())
                    } else {
                        effective_rt
                    }
                } else {
                    effective_rt
                };
                let coerced =
                    if let Some(rt) = &effective_rt { crate::expr::coerce_for_type(&val, Some(rt), proc) } else { val };
                push_logic_line(proc, format!("return {};", coerced));
            } else if proc.return_type.as_ref().is_some_and(|rt| rt != "void") {
                push_logic_line(proc, "return null;".into());
            } else if proc.parameters.iter().any(|p| p.is_out() && p.is_refcursor()) {
                push_logic_line(proc, "return java.util.Collections.emptyList();".into());
            } else {
                push_logic_line(proc, "return;".into());
            }
            Ok(())
        }
        PlStatement::ReturnNext { expression } => {
            let val = crate::expr::expr_to_java(expression, proc);
            push_logic_line(proc, format!("_returnResults.add({});", val));
            Ok(())
        }
        PlStatement::ReturnQuery(query) => {
            // RETURN QUERY EXECUTE v_sql or RETURN QUERY SELECT ...
            // For EXECUTE: TODO — requires dynamic SQL resolution
            // For direct SELECT: generate mapper call + addAll
            let query_str = format!("{:?}", query);
            if query_str.contains("Execute") || query_str.contains("execute") {
                push_logic_line(proc, "// TODO: RETURN QUERY EXECUTE — requires dynamic SQL resolution".into());
            } else {
                push_logic_line(
                    proc,
                    format!("// TODO: RETURN QUERY — {}", query_str.chars().take(80).collect::<String>()),
                );
            }
            Ok(())
        }
        PlStatement::Null => Ok(()),
        PlStatement::Perform { parsed_expr, query, .. } => {
            if let Some(expr) = parsed_expr {
                let val = crate::expr::expr_to_java(expr, proc);
                let trimmed = val.trim();

                let resolved = try_resolve_perform_call(expr, proc, ctx);
                if resolved {
                } else if trimmed.starts_with(|c: char| c.is_ascii_digit()) || trimmed == "null" {
                    push_logic_line(proc, format!("// PERFORM: {};", query.replace('\n', " ")));
                    ctx.unresolved_calls.push(UnresolvedCall {
                        caller: format!("{}.{}", proc.package, proc.proc_name),
                        callee: format!("PERFORM {}", query.replace('\n', " ")),
                        caller_file: proc.source_file.clone(),
                        args: String::new(),
                        hint: "add the defining SQL file to fluxgauss.yaml sources".to_string(),
                        caller_line: 0,
                    });
                } else if val.contains("fluxgaussUnresolvedFn(") {
                    // Issue #153: the unresolved-fn stub must actually run —
                    // commenting it out would silently drop the call. Emit it
                    // as a statement so it throws UnsupportedOperationException.
                    push_logic_line(proc, format!("{};", val));
                } else if val.contains("TOBEFIX") {
                    // Unresolved call exprs render as `/* TOBEFIX ... */ null` — emitting
                    // that as a statement (`null;`) is not valid Java. Keep the marker as
                    // a comment so it still surfaces in collect_tobefix_warnings.
                    push_logic_line(proc, format!("// PERFORM(unresolved): {};", val));
                } else {
                    push_logic_line(proc, format!("{};", val));
                }
            } else {
                push_logic_line(proc, format!("// PERFORM: {};", query.replace('\n', " ")));
                ctx.unresolved_calls.push(UnresolvedCall {
                    caller: format!("{}.{}", proc.package, proc.proc_name),
                    callee: format!("PERFORM {}", query.replace('\n', " ")),
                    caller_file: proc.source_file.clone(),
                    args: String::new(),
                    hint: "add the defining SQL file to fluxgauss.yaml sources".to_string(),
                    caller_line: 0,
                });
            }
            Ok(())
        }
        PlStatement::Raise(raise_stmt) => {
            // Named-exception RAISE (`RAISE e_name [USING MESSAGE = ...]`):
            // PL semantics raise a catchable exception — degrade to
            // BusinessException so WHEN handlers (which all catch
            // BusinessException) can intercept. Two parser shapes carry
            // the name: `condname` (bare `RAISE name;`) and, for
            // `RAISE name USING MESSAGE = ...`, a bare-identifier `message`
            // plus non-empty `options`. Previously both degraded to
            // `log.info`, letting execution continue past the raise
            // (e.g. the recursion depth guard in recursive_validate).
            let raw_msg_pre = raise_stmt.node.message.as_deref().unwrap_or("");
            let bare_ident_msg = !raw_msg_pre.is_empty()
                && raw_msg_pre.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && raw_msg_pre.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
            let named_raise = raise_stmt.node.condname.is_some()
                || (raise_stmt.node.level.is_none()
                    && raise_stmt.node.params.is_empty()
                    && !raise_stmt.node.options.is_empty()
                    && bare_ident_msg);
            if named_raise {
                let fallback_name = raise_stmt.node.condname.clone().unwrap_or_else(|| raw_msg_pre.to_string());
                let msg = raise_stmt
                    .node
                    .options
                    .iter()
                    .find(|o| o.name.eq_ignore_ascii_case("message"))
                    .map(|o| crate::expr::expr_to_java(&o.value, proc))
                    .unwrap_or_else(|| format!("\"{}\"", fallback_name));
                // Carry the condition name so multi-WHEN EXCEPTION blocks can
                // dispatch on a single BusinessException catch (javac rejects
                // duplicate catches of the same type).
                let name_lit = fallback_name.replace('\\', "\\\\").replace('"', "\\\"");
                push_logic_line(proc, format!("throw new BusinessException(\"{}\", {});", name_lit, msg));
                return Ok(());
            }
            let level_str = match &raise_stmt.node.level {
                Some(ogsql_parser::ast::plpgsql::RaiseLevel::Exception) => "exception",
                Some(ogsql_parser::ast::plpgsql::RaiseLevel::Notice) => "notice",
                Some(ogsql_parser::ast::plpgsql::RaiseLevel::Info) => "info",
                Some(ogsql_parser::ast::plpgsql::RaiseLevel::Debug) => "debug",
                Some(ogsql_parser::ast::plpgsql::RaiseLevel::Log) => "log",
                Some(ogsql_parser::ast::plpgsql::RaiseLevel::Warning) => "warning",
                None => "info",
            };
            let raw_msg = raise_stmt.node.message.as_deref().unwrap_or("");
            // Issue #157: bare `RAISE;` (no level/message/params) re-throws the
            // exception being handled — previously degraded to `log.info("")`,
            // silently swallowing the failure and letting execution continue.
            let is_bare_reraise =
                raise_stmt.node.level.is_none() && raise_stmt.node.params.is_empty() && raw_msg.trim().is_empty();
            if is_bare_reraise {
                proc.bare_raise_count += 1;
                match proc.current_catch_var.clone() {
                    // Wrap the caught exception — `throw __eN` would require a
                    // `throws Exception` clause (checked exception); BusinessException
                    // is unchecked and preserves message + cause.
                    Some(evar) => push_logic_line(proc, format!("throw new BusinessException(__SQLERRM__, {evar});")),
                    None => push_logic_line(proc, "throw new BusinessException(__SQLERRM__);".into()),
                }
                return Ok(());
            }
            let msg_for_format = raw_msg.replace('%', "%s");
            let msg_for_slf4j = raw_msg.replace('%', "{}");
            let params_java: Vec<String> =
                raise_stmt.node.params.iter().map(|p| crate::expr::expr_to_java(p, proc)).collect();
            let params_str =
                if params_java.is_empty() { String::new() } else { format!(", {}", params_java.join(", ")) };
            match level_str {
                "exception" => {
                    if params_java.is_empty() {
                        push_logic_line(proc, format!("throw new BusinessException(\"{}\");", msg_for_format));
                    } else {
                        push_logic_line(
                            proc,
                            format!(
                                "throw new BusinessException(String.format(\"{}\"{}));",
                                msg_for_format, params_str
                            ),
                        );
                    }
                }
                "notice" | "info" => {
                    push_logic_line(proc, format!("log.info(\"{}\"{});", msg_for_slf4j, params_str));
                }
                "debug" => {
                    push_logic_line(proc, format!("log.debug(\"{}\"{});", msg_for_slf4j, params_str));
                }
                "warning" => {
                    push_logic_line(proc, format!("log.warn(\"{}\"{});", msg_for_slf4j, params_str));
                }
                _ => {
                    push_logic_line(proc, format!("log.info(\"{}\"{});", msg_for_slf4j, params_str));
                }
            }
            Ok(())
        }
        PlStatement::If(if_stmt) => {
            // Issue #155: 分支内赋值的变量承载条件 SQL 片段 —— 先标记，
            // 供后续 concat 展平发 `${}` 参数而非流不敏感内联。
            mark_branch_assigned_vars(&if_stmt.node.then_stmts, proc);
            for elsif in &if_stmt.node.elsifs {
                mark_branch_assigned_vars(&elsif.stmts, proc);
            }
            mark_branch_assigned_vars(&if_stmt.node.else_stmts, proc);
            let cond = crate::expr::bool_expr_to_java(&if_stmt.node.condition, proc);
            if if_stmt.node.elsifs.is_empty() && if_stmt.node.else_stmts.is_empty() {
                let mut all_concat = true;
                for s in &if_stmt.node.then_stmts {
                    if let PlStatement::Assignment { target, expression } = s {
                        if let Some(var_name) = extract_assignment_target_name(target) {
                            if let Some((target_name, sql_fragment, clause_type)) =
                                detect_sql_concat_append(&var_name, expression, proc)
                            {
                                // Issue #144 batch2b: 同上 —— 循环记录字段片段不外拖
                                if !frag_refs_loop_record(&sql_fragment, proc) {
                                    let chain = proc.sql_concat_chain.entry(target_name).or_default();
                                    let already_exists = chain.iter().any(|(_, f, _)| f == &sql_fragment);
                                    if !already_exists {
                                        chain.push((cond.clone(), sql_fragment, clause_type));
                                    }
                                }
                            } else {
                                all_concat = false;
                            }
                        }
                    } else {
                        all_concat = false;
                    }
                }
                if all_concat && !if_stmt.node.then_stmts.is_empty() {
                    return Ok(());
                }
            }
            push_logic_line(proc, format!("if ({}) {{", cond));
            for s in &if_stmt.node.then_stmts {
                process_statement(s, proc, ctx)?;
            }
            for elsif in &if_stmt.node.elsifs {
                let elsif_cond = crate::expr::bool_expr_to_java(&elsif.condition, proc);
                push_logic_line(proc, format!("}} else if ({}) {{", elsif_cond));
                for s in &elsif.stmts {
                    process_statement(s, proc, ctx)?;
                }
            }
            if !if_stmt.node.else_stmts.is_empty() {
                push_logic_line(proc, "} else {".into());
                for s in &if_stmt.node.else_stmts {
                    process_statement(s, proc, ctx)?;
                }
            }
            push_logic_line(proc, "}".into());
            Ok(())
        }
        PlStatement::Case(case_stmt) => {
            let selector_java = case_stmt.node.expression.as_ref().map(|expr| crate::expr::expr_to_java(expr, proc));
            if let Some(ref sel) = selector_java {
                push_logic_line(proc, format!("// case {}:", sel));
            }
            for (i, when) in case_stmt.node.whens.iter().enumerate() {
                let cond = if let Some(ref sel) = selector_java {
                    let when_val = crate::expr::expr_to_java(&when.condition, proc);
                    let sel_primitive = is_primitive_selector(sel, proc);
                    if sel_primitive {
                        // Issue #192: a NULL-yielding WHEN value must not
                        // unbox — `sel == NULL` is UNKNOWN → no match.
                        if crate::expr::expr_may_be_null_java(&when_val, proc) {
                            format!("(!java.util.Objects.isNull({}) && {} == {})", when_val, sel, when_val)
                        } else {
                            format!("{} == {}", sel, when_val)
                        }
                    } else {
                        format!("{}.equals({})", sel, when_val)
                    }
                } else {
                    // Searched CASE WHEN is a boolean condition — route
                    // through bool_expr_to_java so nullable Boolean
                    // operands get the NULL→false guard (issue #192).
                    crate::expr::bool_expr_to_java(&when.condition, proc)
                };
                let prefix = if i == 0 { "if" } else { "} else if" };
                push_logic_line(proc, format!("{} ({}) {{", prefix, cond));
                for s in &when.stmts {
                    process_statement(s, proc, ctx)?;
                }
            }
            if !case_stmt.node.else_stmts.is_empty() {
                push_logic_line(proc, "} else {".into());
                for s in &case_stmt.node.else_stmts {
                    process_statement(s, proc, ctx)?;
                }
            }
            if !case_stmt.node.whens.is_empty() || !case_stmt.node.else_stmts.is_empty() {
                push_logic_line(proc, "}".into());
            }
            Ok(())
        }
        PlStatement::Block(block_stmt) => {
            // Promote inner Block declarations to method-level scope
            for decl in &block_stmt.node.declarations {
                crate::analyze::process_declaration(decl, proc, &std::collections::HashMap::new(), None);
            }
            let has_exceptions = block_stmt.node.exception_block.is_some();
            let try_line_idx = if has_exceptions {
                push_logic_line(proc, "try {".into());
                Some(proc.java_logic_lines.len() - 1)
            } else {
                None
            };
            for s in &block_stmt.node.body {
                process_statement(s, proc, ctx)?;
                // Stop processing Block body after terminal statement (return/break/Goto)
                if let Some(last) = proc.java_logic_lines.last() {
                    let t = last.trim();
                    if t == "break;" || t.starts_with("return ") || t == "return;" || t == "continue;" {
                        break;
                    }
                }
            }
            // If body ended with terminal, strip the try { line and skip exception handlers
            let ended_with_terminal = proc.java_logic_lines.last().is_some_and(|l| {
                let t = l.trim();
                t == "break;" || t.starts_with("return ") || t == "return;" || t == "continue;"
            });
            if ended_with_terminal {
                if let Some(idx) = try_line_idx {
                    proc.java_logic_lines.remove(idx);
                }
            }
            if has_exceptions && !ended_with_terminal {
                if let Some(exc_block) = &block_stmt.node.exception_block {
                    emit_exception_handlers(proc, &exc_block.handlers, |s, p| process_statement(s, p, ctx))?;
                }
                push_logic_line(proc, "}".into());
            }
            Ok(())
        }
        PlStatement::Loop(loop_stmt) => {
            proc.plain_loop_counter += 1;
            let guard_var = format!("_loopGuard{}", proc.plain_loop_counter);
            push_logic_line(proc, format!("int {} = 0;", guard_var));
            if let Some(label) = &loop_stmt.node.label {
                push_logic_line(proc, format!("{}: while (true) {{", label));
            } else {
                push_logic_line(proc, "while (true) {".into());
            }
            push_logic_line(proc, format!("if (++{} > 1000) {{ break; }}", guard_var));
            for s in &loop_stmt.node.body {
                process_statement(s, proc, ctx)?;
                if let Some(last) = proc.java_logic_lines.last() {
                    if is_terminal_statement(last) {
                        break;
                    }
                }
            }
            push_logic_line(proc, "}".into());
            Ok(())
        }
        PlStatement::While(while_stmt) => {
            let cond_raw = crate::expr::bool_expr_to_java(&while_stmt.node.condition, proc);
            // `while (false)` 的循环体在 JLS 下不可达（`if (false)` 有豁免，
            // `while` 没有）——TOBEFIX 降级条件发成字面 false 时 javac 报
            // "无法访问的语句"。`java.lang.Boolean.FALSE` 不是编译期常量，
            // 运行时同样永不进入，语义等价。
            let cond = {
                let no_comments = regex::Regex::new(r"/\*.*?\*/").unwrap().replace_all(&cond_raw, "");
                if no_comments.trim() == "false" {
                    match cond_raw.rfind("false") {
                        Some(i) => format!("{}java.lang.Boolean.FALSE{}", &cond_raw[..i], &cond_raw[i + 5..]),
                        None => "java.lang.Boolean.FALSE".to_string(),
                    }
                } else {
                    cond_raw
                }
            };
            if let Some(label) = &while_stmt.node.label {
                push_logic_line(proc, format!("{}: while ({}) {{", label, cond));
            } else {
                push_logic_line(proc, format!("while ({}) {{", cond));
            }
            for s in &while_stmt.node.body {
                process_statement(s, proc, ctx)?;
                if let Some(last) = proc.java_logic_lines.last() {
                    if is_terminal_statement(last) {
                        break;
                    }
                }
            }
            push_logic_line(proc, "}".into());
            Ok(())
        }
        PlStatement::For(for_stmt) => {
            let var = crate::naming::snake_to_camel(&for_stmt.node.variable);
            // Range-FOR counter of an enclosing loop still in scope: a nested
            // `for (int i = ...)` would be a javac shadowing error, so the
            // inner loop reuses the outer java var guarded by save/restore.
            let mut range_restore: Option<String> = None;
            let mut active_range_push: Option<String> = None;
            match &for_stmt.node.kind {
                ogsql_parser::ast::plpgsql::PlForKind::Range { low, high, step, reverse } => {
                    let lo = crate::expr::expr_to_java(low, proc);
                    let hi = crate::expr::expr_to_java(high, proc);
                    let lo_safe = if crate::expr::is_nullish_java_expr(&lo) { "0".to_string() } else { lo };
                    let hi_safe = if crate::expr::is_nullish_java_expr(&hi) { "0".to_string() } else { hi };
                    let iter_var = var.clone();
                    // Track the counter so body references resolve via the declared-variable
                    // path. When the var is ALREADY declared (e.g. `i INTEGER := NULL` driven
                    // by an earlier WHILE), keep its type and reuse it in the loop header —
                    // javac forbids a for-init `int i` shadowing a method-level `i`. Only
                    // pure loop counters get the inline `int` declaration.
                    let var_lower = for_stmt.node.variable.to_lowercase();
                    // A real SQL-declared var (absent from range_loop_counters) is
                    // reused in the loop header; a synthetic counter (auto-created
                    // here) keeps its own inline `int` per loop.
                    let pre_declared =
                        proc.local_vars.contains_key(&var_lower) && !proc.range_loop_counters.contains(&var_lower);
                    if !proc.local_vars.contains_key(&var_lower) {
                        proc.local_vars.insert(var_lower.clone(), "int".into());
                        proc.range_loop_counters.insert(var_lower.clone());
                        // Issue #144 batch4d (Python `_for_range_vars` 对偶):
                        // 该计数器是循环临时变量 —— `':' || n` 产出位置绑定
                        // 文本而非 mapper 参数。
                        proc.for_range_vars.insert(var_lower.clone());
                    }
                    // Issue #136-E: bounds must be numeric for `counter <= bound`
                    // and the counter assignment — record/Map reads yield Object
                    // (null-safe long extraction) and a boxed Long counter rejects
                    // a bare int literal (`for (vI = 1; ...)`).
                    let counter_ty = proc.local_vars.get(&var_lower).cloned().unwrap_or_else(|| "int".into());
                    let lo_bound = crate::expr::coerce_range_for_bound(&lo_safe, &counter_ty);
                    let hi_bound = crate::expr::coerce_range_for_bound(&hi_safe, &counter_ty);
                    // Nested same-name counter: the enclosing loop's `int i`
                    // is still in scope — reuse it (no `int`) and bracket the
                    // inner loop with save/restore so the outer counter keeps
                    // its value (PL/pgSQL loop vars are block-scoped shadows).
                    let collides_with_enclosing = proc.active_range_fors.contains(&var_lower);
                    if collides_with_enclosing && !pre_declared {
                        proc.range_for_save_counter += 1;
                        let save_var = format!("__forSave{}_{}", iter_var, proc.range_for_save_counter);
                        push_logic_line(proc, format!("int {} = {};", save_var, iter_var));
                        range_restore = Some(format!("{} = {};", iter_var, save_var));
                    }
                    active_range_push = Some(var_lower);
                    let reuse_header = pre_declared || collides_with_enclosing;
                    let step_code = match step {
                        Some(s) => {
                            let s_val = crate::expr::expr_to_java(s, proc);
                            format!("{} += {}", iter_var, s_val)
                        }
                        None => format!("{}++", iter_var),
                    };
                    let header = if reuse_header {
                        // Reuse the enclosing/method-level declaration; no `int` in the init.
                        if *reverse {
                            format!(
                                "for ({} = {}; {} >= {}; {}--) {{",
                                iter_var, hi_bound, iter_var, lo_bound, iter_var
                            )
                        } else {
                            format!("for ({} = {}; {} <= {}; {}) {{", iter_var, lo_bound, iter_var, hi_bound, step_code)
                        }
                    } else if *reverse {
                        format!(
                            "for (int {} = {}; {} >= {}; {}--) {{",
                            iter_var, hi_bound, iter_var, lo_bound, iter_var
                        )
                    } else {
                        format!("for (int {} = {}; {} <= {}; {}) {{", iter_var, lo_bound, iter_var, hi_bound, step_code)
                    };
                    push_logic_line(proc, header);
                }
                ogsql_parser::ast::plpgsql::PlForKind::Query { query, .. } => {
                    let clean_sql = strip_sql_comments(query).replace('\n', " ");
                    let resolved_sql = strip_execute_prefix(&clean_sql);

                    let (sql_text, dynamic_conditions, extra_params, base_sql) = if is_variable_reference(resolved_sql)
                    {
                        let var_name = resolved_sql.trim();
                        if let Some(resolved) = resolve_dynamic_sql_text(proc, var_name) {
                            let conditions = collect_dynamic_conditions(proc, var_name);
                            let params = collect_extra_params_from_template(proc, var_name);
                            (resolved.clone(), conditions, params, resolved)
                        } else {
                            (clean_sql.clone(), Vec::new(), Vec::new(), String::new())
                        }
                    } else {
                        (clean_sql.clone(), Vec::new(), Vec::new(), String::new())
                    };

                    push_logic_line(proc, format!("// for {} in query: {}", var, clean_sql));
                    proc.local_vars.insert(for_stmt.node.variable.to_lowercase(), "Map<String, Object>".into());
                    proc.local_var_defaults.remove(&for_stmt.node.variable);
                    // Issue #144 batch3/batch1b: 循环记录变量注册为 Map 并登记
                    // loop_vars，循环体内 r_date.xxx / s.diff_column 才能走
                    // 记录字段分支（Python `_loop_vars` 对偶）。
                    proc.loop_vars.insert(for_stmt.node.variable.to_lowercase());
                    proc.imports.insert("import java.util.List;".to_string());
                    proc.imports.insert("import java.util.Map;".to_string());
                    proc.imports.insert("import java.util.ArrayList;".to_string());

                    let method_id = dml_method_name("select", &proc.proc_name, ctx, None);
                    let args = build_mapper_call_args(proc);

                    proc.dml_statements.push(DmlStatement {
                        sql_type: DmlType::Select,
                        method_id: method_id.clone(),
                        sql_text,
                        result_type: Some("Map<String, Object>".to_string()),
                        returns_list: true,
                        extra_params,
                        dynamic_conditions,
                        base_sql,
                        ..Default::default()
                    });

                    proc.for_loop_counter += 1;
                    let list_var = if proc.for_loop_counter <= 1 {
                        format!("{}List", var)
                    } else {
                        format!("{}List{}", var, proc.for_loop_counter)
                    };
                    push_logic_line(
                        proc,
                        format!("List<Map<String, Object>> {} = mapper.{}({});", list_var, method_id, args),
                    );
                    push_logic_line(proc, format!("if ({} == null) {} = new ArrayList<>();", list_var, list_var));
                    push_logic_line(proc, format!("for (Map<String, Object> {} : {}) {{", var, list_var));
                }
                ogsql_parser::ast::plpgsql::PlForKind::Cursor { cursor_name, .. } => {
                    // Source cursor name in the stub comment, not a resolved
                    // expression — keeps the comment readable for untracked cursors.
                    let cursor_java = crate::expr::get_column_ref_name(cursor_name)
                        .unwrap_or_else(|| crate::expr::expr_to_java(cursor_name, proc));
                    push_logic_line(proc, format!("// for {} in cursor {}", var, cursor_java));
                    proc.local_vars.insert(for_stmt.node.variable.to_lowercase(), "Map<String, Object>".into());
                    proc.local_var_defaults.remove(&for_stmt.node.variable);
                    proc.loop_vars.insert(for_stmt.node.variable.to_lowercase());
                    proc.imports.insert("import java.util.List;".to_string());
                    proc.imports.insert("import java.util.Map;".to_string());
                    proc.imports.insert("import java.util.ArrayList;".to_string());

                    let cursor_name_str = match cursor_name {
                        ogsql_parser::ast::Expr::ColumnRef(name) | ogsql_parser::ast::Expr::PlVariable(name) => {
                            name.last().map(|s| s.as_str()).unwrap_or("")
                        }
                        _ => "",
                    };

                    let cursor_query = if !cursor_name_str.is_empty() {
                        proc.cursor_decls.get(cursor_name_str).cloned()
                    } else {
                        None
                    };

                    if let Some(query_sql) = cursor_query {
                        let clean_sql = query_sql.replace('\n', " ");
                        let method_id = dml_method_name("select", &proc.proc_name, ctx, None);
                        let args = build_mapper_call_args(proc);

                        proc.dml_statements.push(DmlStatement {
                            sql_type: DmlType::Select,
                            method_id: method_id.clone(),
                            sql_text: clean_sql,
                            result_type: Some("Map<String, Object>".to_string()),
                            // The materialization below assigns the mapper
                            // result to `List<Map<...>>` — the mapper method
                            // must be generated with a List return type.
                            returns_list: true,
                            ..Default::default()
                        });

                        proc.for_loop_counter += 1;
                        let list_var = if proc.for_loop_counter <= 1 {
                            format!("{}List", var)
                        } else {
                            format!("{}List{}", var, proc.for_loop_counter)
                        };
                        push_logic_line(
                            proc,
                            format!("List<Map<String, Object>> {} = mapper.{}({});", list_var, method_id, args),
                        );
                        push_logic_line(proc, format!("if ({} == null) {} = new ArrayList<>();", list_var, list_var));
                        push_logic_line(proc, format!("for (Map<String, Object> {} : {}) {{", var, list_var));
                    } else {
                        push_logic_line(proc, format!("for (Map<String, Object> {} : java.util.Collections.<Map<String, Object>>emptyList()) {{", var));
                    }
                }
            }
            if let Some(v) = &active_range_push {
                proc.active_range_fors.push(v.clone());
            }
            let dml_len_before_body = proc.dml_statements.len();
            for s in &for_stmt.node.body {
                process_statement(s, proc, ctx)?;
            }
            // Issue #144 batch5g (Python `_process_for` 记录循环变量 DML 展开
            // 对偶): FOR r IN query/cursor（%ROWTYPE，循环体内注册为
            // Map<String,Object>）的循环体 DML 若引用 `r.field`，改写为
            // `#{r_field}` 占位符并登记 `(r_field, "Object")` extra_param；
            // 裸 `r` 引用兜底登记 `(rJava, "Object")`。
            let var_lower_f = for_stmt.node.variable.to_lowercase();
            // 注意 Python 仅 Cursor 分支落到该后处理（Query/Range 分支提前
            // return）—— Query-FOR 的 `r.field` 保持 `#{rJava.fieldCamel}`
            // 点号方言 + 整记录 Map 实参，这里必须同样只覆盖 Cursor。
            let is_record_loop_var = matches!(for_stmt.node.kind, ogsql_parser::ast::plpgsql::PlForKind::Cursor { .. })
                && proc.local_vars.get(&var_lower_f).is_some_and(|t| t.starts_with("Map<"));
            if is_record_loop_var {
                expand_record_loop_var_dmls(proc, &for_stmt.node.variable, &var, dml_len_before_body);
            }
            push_logic_line(proc, "}".into());
            if let Some(restore) = range_restore {
                push_logic_line(proc, restore);
            }
            if active_range_push.is_some() {
                proc.active_range_fors.pop();
            }
            Ok(())
        }
        PlStatement::ForEach(foreach_stmt) => {
            let var = crate::naming::snake_to_camel(&foreach_stmt.node.variable);
            let expr = crate::expr::expr_to_java(&foreach_stmt.node.expression, proc);
            push_logic_line(proc, format!("for (Object {} : (Iterable<?>) ({})) {{", var, expr));
            for s in &foreach_stmt.node.body {
                process_statement(s, proc, ctx)?;
            }
            push_logic_line(proc, "}".into());
            Ok(())
        }
        PlStatement::Exit { label, condition } => {
            if ctx.sm_enum_name.is_some() {
                // Issue #145 B5a: 状态机内 EXIT WHEN 必须保留条件——此前
                // 无条件 running=false 使 FETCH 循环首行即终止（label 在
                // FETCH 之前的重试标签被当成顺序状态播种）。EXIT 只跳出
                // 最内层循环（FETCH while / for / while），由各 case 末尾
                // 的 break 结束本趟状态。
                match condition {
                    Some(c) => {
                        let cond = crate::expr::bool_expr_to_java(c, proc);
                        push_logic_line(proc, format!("if ({}) {{ break; }}", cond));
                    }
                    None => {
                        push_logic_line(proc, "break;".into());
                    }
                }
            } else {
                match (label, condition) {
                    (Some(l), Some(c)) => {
                        let cond = crate::expr::bool_expr_to_java(c, proc);
                        push_logic_line(proc, format!("if ({}) {{ break {}; }}", cond, l));
                    }
                    (Some(l), None) => {
                        push_logic_line(proc, format!("break {};", l));
                    }
                    (None, Some(c)) => {
                        let cond = crate::expr::bool_expr_to_java(c, proc);
                        push_logic_line(proc, format!("if ({}) {{ break; }}", cond));
                    }
                    (None, None) => {
                        push_logic_line(proc, "break;".into());
                    }
                }
            }
            Ok(())
        }
        PlStatement::Continue { label, condition } => {
            if ctx.sm_enum_name.is_some() {
                push_logic_line(proc, "break;".into());
            } else {
                match (label, condition) {
                    (Some(l), Some(c)) => {
                        let cond = crate::expr::bool_expr_to_java(c, proc);
                        push_logic_line(proc, format!("if ({}) {{ continue {}; }}", cond, l));
                    }
                    (Some(l), None) => {
                        push_logic_line(proc, format!("continue {};", l));
                    }
                    (None, Some(c)) => {
                        let cond = crate::expr::bool_expr_to_java(c, proc);
                        push_logic_line(proc, format!("if ({}) {{ continue; }}", cond));
                    }
                    (None, None) => {
                        push_logic_line(proc, "continue;".into());
                    }
                }
            }
            Ok(())
        }
        PlStatement::Open(open_stmt) => {
            let cursor_java = crate::expr::expr_to_java(&open_stmt.node.cursor, proc);

            use ogsql_parser::ast::Expr;
            let raw_cursor_name = match &open_stmt.node.cursor {
                Expr::ColumnRef(name) | Expr::PlVariable(name) if name.len() == 1 => ident_string(&name[0]),
                _ => cursor_java.clone(),
            };
            let raw_cursor_java = crate::naming::snake_to_camel(&raw_cursor_name);

            let is_out_refcursor = proc.refcursor_out_params.contains(&raw_cursor_java);

            #[allow(clippy::type_complexity)]
            let (sql_text_opt, using_args, dynamic_conditions, _extra_params, base_sql): (
                Option<String>,
                Vec<ogsql_parser::ast::Expr>,
                Vec<crate::types::DynamicCondition>,
                Vec<(String, String)>,
                String,
            ) = match &open_stmt.node.kind {
                ogsql_parser::ast::plpgsql::PlOpenKind::ForQuery { query, .. } => {
                    if query.contains("||") || query.trim().starts_with('\'') {
                        push_logic_line(
                            proc,
                            format!(
                                "/* OPEN {} FOR {} — dynamic SQL, not materializable */",
                                cursor_java,
                                query.replace("*/", "*\\/")
                            ),
                        );
                        return Ok(());
                    }
                    let clean = query.trim().trim_end_matches(';').to_string();
                    let resolved_clean = strip_execute_prefix(&clean);
                    if is_variable_reference(resolved_clean) {
                        let var_name = resolved_clean.trim();
                        if let Some(resolved) = resolve_dynamic_sql_text(proc, var_name) {
                            let conditions = collect_dynamic_conditions(proc, var_name);
                            let params = collect_extra_params_from_template(proc, var_name);
                            (Some(resolved.clone()), Vec::new(), conditions, params, resolved)
                        } else {
                            (Some(clean), Vec::new(), Vec::new(), Vec::new(), String::new())
                        }
                    } else {
                        (Some(clean), Vec::new(), Vec::new(), Vec::new(), String::new())
                    }
                }
                ogsql_parser::ast::plpgsql::PlOpenKind::Simple { arguments } => {
                    let decl_sql = proc
                        .cursor_decls
                        .get(&raw_cursor_name)
                        .or_else(|| proc.cursor_decls.get(&raw_cursor_name.to_lowercase()))
                        .cloned();
                    (decl_sql, arguments.clone(), Vec::new(), Vec::new(), String::new())
                }
                ogsql_parser::ast::plpgsql::PlOpenKind::ForExecute { query, using_args } => {
                    if let Some(var_name) = extract_var_name_from_expr(query) {
                        if let Some(resolved) = resolve_dynamic_sql_text(proc, &var_name) {
                            let conditions = collect_dynamic_conditions(proc, &var_name);
                            let params = collect_extra_params_from_template(proc, &var_name);
                            (Some(resolved.clone()), using_args.clone(), conditions, params, resolved)
                        } else {
                            let sql_str = crate::expr::expr_to_java(query, proc);
                            push_logic_line(
                                proc,
                                format!(
                                    "/* OPEN {} FOR EXECUTE {} — could not resolve dynamic SQL */",
                                    cursor_java,
                                    sql_str.replace("*/", "*\\/")
                                ),
                            );
                            return Ok(());
                        }
                    } else {
                        let sql_str = crate::expr::expr_to_java(query, proc);
                        let using_str = if using_args.is_empty() {
                            String::new()
                        } else {
                            format!(
                                " USING {}",
                                using_args
                                    .iter()
                                    .map(|a| crate::expr::expr_to_java(a, proc))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        };
                        push_logic_line(
                            proc,
                            format!(
                                "/* OPEN {} FOR EXECUTE {}{} */",
                                cursor_java,
                                sql_str.replace("*/", "*\\/"),
                                using_str.replace("*/", "*\\/")
                            ),
                        );
                        return Ok(());
                    }
                }
                _ => {
                    push_logic_line(proc, format!("/* OPEN {} */", cursor_java));
                    return Ok(());
                }
            };

            if let Some(raw_sql) = sql_text_opt {
                let sql_text = preprocess_cursor_sql(&raw_sql, &using_args, proc);
                let method_id = dml_method_name("select", &proc.proc_name, ctx, None);
                let result_var = format!("{}Result", raw_cursor_java);
                let index_var = format!("{}Idx", raw_cursor_java);

                proc.dml_statements.push(DmlStatement {
                    sql_type: DmlType::Select,
                    method_id: method_id.clone(),
                    sql_text,
                    result_type: Some("Map<String, Object>".to_string()),
                    returns_list: true,
                    dynamic_conditions,
                    base_sql,
                    ..Default::default()
                });

                let args = build_mapper_call_args(proc);
                push_logic_line(proc, format!("{} = mapper.{}({});", result_var, method_id, args));
                push_logic_line(
                    proc,
                    format!("if ({} == null) {} = new java.util.ArrayList<>();", result_var, result_var),
                );
                if !is_out_refcursor {
                    push_logic_line(proc, format!("{} = 0;", index_var));
                }

                proc.open_cursors.insert(
                    raw_cursor_java.clone(),
                    crate::types::CursorInfo {
                        query: raw_sql,
                        into_vars: Vec::new(),
                        is_open: true,
                        result_var: Some(result_var),
                        index_var: Some(index_var),
                    },
                );
                proc.open_cursors.insert(
                    raw_cursor_name.to_lowercase(),
                    crate::types::CursorInfo {
                        query: String::new(),
                        into_vars: Vec::new(),
                        is_open: true,
                        result_var: Some(format!("{}Result", raw_cursor_java)),
                        index_var: Some(format!("{}Idx", raw_cursor_java)),
                    },
                );
            }
            Ok(())
        }
        PlStatement::Fetch(fetch_stmt) => {
            let cursor_name_str = match &fetch_stmt.node.cursor {
                ogsql_parser::ast::Expr::ColumnRef(name) | ogsql_parser::ast::Expr::PlVariable(name)
                    if name.len() == 1 =>
                {
                    ident_string(&name[0])
                }
                _ => "cursor".into(),
            };
            let cursor_java = crate::naming::snake_to_camel(&cursor_name_str);

            let cursor_info = proc
                .open_cursors
                .get(&cursor_java)
                .or_else(|| proc.open_cursors.get(&cursor_name_str))
                .or_else(|| proc.open_cursors.get(&cursor_name_str.to_lowercase()))
                .cloned();

            if let Some(info) = cursor_info {
                if let (Some(rv), Some(iv)) = (&info.result_var, &info.index_var) {
                    push_logic_line(proc, format!("found = {} < {}.size();", iv, rv));
                    let into_exprs = &fetch_stmt.node.into;
                    if !into_exprs.is_empty() {
                        push_logic_line(proc, "if (found) {".into());
                        push_logic_line(proc, format!("    Map<String, Object> _row = {}.get({});", rv, iv));
                        push_logic_line(proc, format!("    {}++;", iv));
                        for into_expr in into_exprs {
                            let var_name = match into_expr {
                                ogsql_parser::ast::Expr::ColumnRef(name)
                                | ogsql_parser::ast::Expr::PlVariable(name)
                                    if name.len() == 1 =>
                                {
                                    ident_string(&name[0])
                                }
                                _ => continue,
                            };
                            let var_java = crate::naming::snake_to_camel(&var_name);
                            let (type_str, _) = resolve_var_type(proc, &var_name);
                            // Issue #145 B5d: %ROWTYPE 记录变量的 INTO 目标是
                            // 整行记录——游标行本身就是扁平 Map（键为列名），
                            // `_row.get("r_x")` 永远取不到嵌套键，行恒为 null。
                            // 记录变量直接整体赋值。
                            if proc.rowtype_field_types.contains_key(&var_name.to_lowercase())
                                && (type_str.contains("Map") || type_str == "Object")
                            {
                                push_logic_line(proc, format!("    {} = (Map<String, Object>) _row;", var_java));
                                continue;
                            }
                            let (cast_expr, is_set_call) = row_extraction_expr("_row", &var_name, type_str);
                            if is_set_call {
                                push_logic_line(proc, format!("    {}{};", var_java, cast_expr));
                            } else if !cast_expr.is_empty() {
                                push_logic_line(proc, format!("    {} = {};", var_java, cast_expr));
                            }
                        }
                        push_logic_line(proc, "}".into());
                    }
                    return Ok(());
                }
            }
            push_logic_line(proc, format!("found = false; // FETCH {} — cursor not materialized", cursor_java));
            Ok(())
        }
        PlStatement::Close { cursor } => {
            // Render the source cursor name (not the resolved expression) so the
            // stub comment stays readable even when the cursor isn't tracked.
            let cur =
                crate::expr::get_column_ref_name(cursor).unwrap_or_else(|| crate::expr::expr_to_java(cursor, proc));
            push_logic_line(proc, format!("// CLOSE {};", cur));
            Ok(())
        }
        PlStatement::Move { cursor, .. } => {
            let _cur = crate::expr::expr_to_java(cursor, proc);
            let cur_name = format!("{:?}", cursor);
            let idx_var = format!("{}Idx", snake_to_camel(&cur_name.replace('"', "")));
            push_logic_line(proc, format!("{}++;", idx_var));
            Ok(())
        }
        PlStatement::GetDiagnostics(gd) => {
            for item in &gd.node.items {
                let var_name = match &item.target {
                    ogsql_parser::ast::Expr::PlVariable(name) => name.join("."),
                    ogsql_parser::ast::Expr::ColumnRef(name) => name.join("."),
                    _ => continue,
                };
                let var_java = snake_to_camel(&var_name);
                match item.item {
                    ogsql_parser::ast::plpgsql::GetDiagItemKind::RowCount => {
                        let var_type =
                            proc.local_vars.get(&var_name.to_lowercase()).map(|s| s.as_str()).unwrap_or("Integer");
                        if var_type == "int" {
                            push_logic_line(proc, format!("{} = __ROWCOUNT__;", var_java));
                        } else {
                            push_logic_line(proc, format!("{} = Integer.valueOf(__ROWCOUNT__);", var_java));
                        }
                    }
                    _ => {
                        push_logic_line(
                            proc,
                            format!("// GET DIAGNOSTICS {} = {} — manual review needed", var_java, item.item),
                        );
                    }
                }
            }
            Ok(())
        }
        PlStatement::Commit { .. } => {
            push_logic_line(proc, "// COMMIT;".into());
            Ok(())
        }
        PlStatement::Rollback { to_savepoint, .. } => {
            if let Some(sp) = to_savepoint {
                let sp_var = snake_to_camel(sp);
                proc.imports
                    .insert("import org.springframework.transaction.interceptor.TransactionAspectSupport;".into());
                push_logic_line(
                    proc,
                    format!("TransactionAspectSupport.currentTransactionStatus().rollbackToSavepoint({});", sp_var),
                );
            } else {
                proc.imports
                    .insert("import org.springframework.transaction.interceptor.TransactionAspectSupport;".into());
                push_logic_line(proc,
                    "try { TransactionAspectSupport.currentTransactionStatus().setRollbackOnly(); } catch (Exception _tx) {}".into(),
                );
            }
            Ok(())
        }
        PlStatement::Savepoint { name } => {
            proc.imports.insert("import java.sql.Savepoint;".to_string());
            let sp_var = snake_to_camel(name);
            push_logic_line(proc, format!("Savepoint {} = connection.setSavepoint(\"{}\");", sp_var, name));
            Ok(())
        }
        PlStatement::ReleaseSavepoint { name } => {
            push_logic_line(proc, format!("// RELEASE SAVEPOINT {} — not needed in Spring managed transaction", name));
            Ok(())
        }
        PlStatement::SetTransaction { .. } => {
            push_logic_line(proc, "// SET TRANSACTION;".into());
            Ok(())
        }
        PlStatement::VariableSet(_) => {
            push_logic_line(proc, "// SET variable;".into());
            Ok(())
        }
        PlStatement::VariableReset(_) => {
            push_logic_line(proc, "// RESET variable;".into());
            Ok(())
        }
        PlStatement::Goto { label } => {
            if let Some(ref enum_name) = ctx.sm_enum_name {
                if ctx.sm_labels.contains(label) {
                    let goto_state = crate::naming::snake_to_pascal(label);
                    push_logic_line(proc, format!("currentState = {}.{};", enum_name, goto_state));
                } else {
                    push_logic_line(proc, "running = false;".into());
                }
                push_logic_line(proc, "break;".into());
            } else {
                push_logic_line(proc, format!("// GOTO {} — will be rewritten by pattern analysis", label));
            }
            Ok(())
        }
        PlStatement::Execute(execute) => {
            process_execute_stmt(&execute.node, proc, ctx);
            Ok(())
        }
        PlStatement::ProcedureCall(call) => {
            process_procedure_call(&call.node, proc, ctx);
            Ok(())
        }
        PlStatement::Sql(sql_text) => {
            // Issue #124 P1-3 (review #129): pair the `coll(i)` half of a
            // misparsed `coll(i) := v` (or `coll(i).field := v`) with this
            // `:= v` / `. field := v` fragment.
            let sql_trimmed = sql_text.trim_start();
            if (sql_trimmed.starts_with(":=") || sql_trimmed.starts_with('.')) && ctx.pending_coll_elem_assign.is_some()
            {
                let (base, idx, elem) = ctx.pending_coll_elem_assign.take().unwrap();
                if sql_trimmed.starts_with('.') {
                    // `. field := expr` — record-element field write:
                    // `((Map) coll.get(i-1)).put("field", v)`.
                    let field_part = sql_trimmed.split(":=").next().unwrap_or("");
                    let field = field_part.trim_start_matches('.').trim();
                    let rhs = sql_trimmed.split(":=").nth(1).unwrap_or("").trim();
                    let val = parse_select_expr(rhs).map(|e| {
                        let mut v = crate::expr::expr_to_java(&e, proc);
                        v = crate::expr::maybe_deref_promoted(&v, proc);
                        v
                    });
                    // Only emit the Map cast when the element type is
                    // Map/Object/? — a concrete scalar element
                    // (`List<String>`) makes the cast a compile error
                    // (review #129 §4).
                    // Review #129 S1: unknown element type must NOT default to
                    // emitting the Map cast — degrade to comment instead.
                    let elem_is_maplike = elem
                        .as_deref()
                        .map(|e| {
                            let el = e.trim();
                            el.contains("Map") || el == "Object" || el == "?" || el.is_empty()
                        })
                        .unwrap_or(false);
                    match (field.is_empty(), val, elem_is_maplike) {
                        (false, Some(v), true) => {
                            let field_camel = crate::naming::snake_to_camel(field);
                            push_logic_line(
                                proc,
                                format!(
                                    "((java.util.Map<String, Object>) {}.get({} - 1)).put(\"{}\", {});",
                                    base,
                                    crate::expr::coll_idx_java(&idx, proc),
                                    field_camel,
                                    v
                                ),
                            );
                        }
                        _ => {
                            // Review #129 S5: a skipped record-field write must
                            // not be silent — count it into unresolved_calls so
                            // it shows up in the conversion report next to
                            // `Unresolved: N` instead of only a code comment.
                            ctx.unresolved_calls.push(crate::types::UnresolvedCall {
                                caller: format!("{}.{}", proc.package, proc.proc_name),
                                callee: format!("{}.{}({}).{}", base, "<coll>", idx, field),
                                caller_file: proc.source_file.clone(),
                                args: rhs.to_string(),
                                hint: "collection element type is not record/map — field write emitted as comment"
                                    .into(),
                                caller_line: 0,
                            });
                            push_logic_line(
                                proc,
                                format!(
                                    "// {}({}) {} := {} — record field write skipped (element type is not a record map)",
                                    base, idx, field, rhs
                                ),
                            );
                        }
                    }
                    return Ok(());
                }
                if sql_trimmed.starts_with(":=") {
                    let rhs = sql_text.trim().trim_start_matches(":=").trim();
                    let val = parse_select_expr(rhs).map(|e| {
                        let mut v = crate::expr::expr_to_java(&e, proc);
                        v = crate::expr::maybe_deref_promoted(&v, proc);
                        match &elem {
                            Some(et) => crate::expr::coerce_for_type(&v, Some(et), proc),
                            None => v,
                        }
                    });
                    match val {
                        Some(v) => {
                            // Auto-extend before set (review #129): Oracle
                            // requires a prior EXTEND and raises otherwise;
                            // padding with nulls keeps generated code total.
                            let idx_java = crate::expr::coll_idx_java(&idx, proc);
                            // Review #129 R4: a non-trivial index (function
                            // call, NEXT/ternary, arithmetic) would be
                            // evaluated twice (while + set) — bind it once.
                            // Bare identifiers/literals stay inline.
                            let idx_simple = idx.chars().all(|c| c.is_alphanumeric() || c == '_');
                            let idx_ref = if idx_simple {
                                idx_java
                            } else {
                                ctx.coll_idx_counter += 1;
                                let local = format!("_collIdx{}", ctx.coll_idx_counter);
                                push_logic_line(proc, format!("final int {} = {};", local, idx_java));
                                local
                            };
                            push_logic_line(
                                proc,
                                format!("while ({}.size() < {}) {{ {}.add(null); }}", base, idx_ref, base),
                            );
                            push_logic_line(proc, format!("{}.set({} - 1, {});", base, idx_ref, v));
                        }
                        None => {
                            push_logic_line(
                                proc,
                                format!("// {}({}) := {} — RHS expression could not be parsed", base, idx, rhs),
                            );
                        }
                    }
                    return Ok(());
                }
            }
            if let Some(dml_type) = detect_dml_type(sql_text) {
                let method_id = dml_method_name(
                    match dml_type {
                        DmlType::Select => "select",
                        DmlType::Insert => "insert",
                        DmlType::Update => "update",
                        DmlType::Delete => "delete",
                    },
                    &proc.proc_name,
                    ctx,
                    None,
                );
                let args = build_mapper_call_args(proc);
                let clean_sql = clean_sql_for_mapper(sql_text, dml_type);
                let is_select = matches!(dml_type, DmlType::Select);

                if is_select {
                    let into_var = extract_into_var_from_text(sql_text);
                    let into_vars_count = extract_into_var_count_from_text(sql_text);

                    if let Some(var_name) = &into_var {
                        let is_out = proc.parameters.iter().any(|p| p.name == *var_name && p.is_out());
                        if is_out {
                            let var_java = snake_to_camel(var_name);
                            proc.dml_statements.push(DmlStatement {
                                sql_type: dml_type,
                                method_id: method_id.clone(),
                                sql_text: clean_sql,
                                result_type: Some("Object".to_string()),
                                ..Default::default()
                            });
                            push_logic_line(
                                proc,
                                out_param_set_expr(&var_java, method_id.as_str(), args.as_str(), proc),
                            );
                        } else {
                            let var_java = snake_to_camel(var_name);
                            let declared_type = proc
                                .local_vars
                                .get(&var_name.to_lowercase())
                                .cloned()
                                .unwrap_or_else(|| "Object".to_string());
                            let java_type = infer_select_result_type(&declared_type, &clean_sql);

                            proc.dml_statements.push(DmlStatement {
                                sql_type: dml_type,
                                method_id: method_id.clone(),
                                sql_text: clean_sql,
                                result_type: Some(java_type.clone()),
                                ..Default::default()
                            });
                            push_logic_line(
                                proc,
                                if java_type != declared_type {
                                    format!("String _{} = mapper.{}({});", var_name, method_id, args)
                                } else {
                                    format!("{} = mapper.{}({});", var_java, method_id, args)
                                },
                            );
                        }
                    } else if into_vars_count > 1 {
                        let var_name = next_select_var_name(proc);
                        proc.dml_statements.push(DmlStatement {
                            sql_type: dml_type,
                            method_id: method_id.clone(),
                            sql_text: clean_sql,
                            result_type: Some("Map<String, Object>".to_string()),
                            ..Default::default()
                        });
                        push_logic_line(
                            proc,
                            format!("Map<String, Object> {} = mapper.{}({});", var_name, method_id, args),
                        );
                        proc.imports.insert("import java.util.Map;".to_string());
                        if let Some(caps) = capture_into_regex().captures(sql_text) {
                            let into_vars_str = caps.get(1).unwrap().as_str();
                            let into_var_names: Vec<&str> = into_vars_str.split(',').map(|s| s.trim()).collect();
                            push_logic_line(proc, format!("if ({} != null) {{", var_name));
                            for iv in &into_var_names {
                                let iv_java = snake_to_camel(iv);
                                let (type_str, is_out_param) = resolve_var_type(proc, iv);
                                let declared_type = type_str.to_string();
                                // Issue #192: null-preserving `_toX` helpers —
                                // SQL NULL / missing column → Java null.
                                let (extraction, is_set_call) = if is_out_param {
                                    let inner = match declared_type.as_str() {
                                         "Long" | "long" => format!(".set(_toLong({}.get(\"{}\")))", var_name, iv),
                                         "Integer" | "int" => format!(".set(_toInteger({}.get(\"{}\")))", var_name, iv),
                                          "String" => format!(".set({}.get(\"{}\") instanceof String ? (String) {}.get(\"{}\") : {}.get(\"{}\") != null ? String.valueOf({}.get(\"{}\")) : null)", var_name, iv, var_name, iv, var_name, iv, var_name, iv),
                                         t if t.contains("BigDecimal") => format!(".set(_toBigDecimal({}.get(\"{}\")))", var_name, iv),
                                         "Double" | "double" => format!(".set(_toDouble({}.get(\"{}\")))", var_name, iv),
                                         "Float" | "float" => format!(".set(_toFloat({}.get(\"{}\")))", var_name, iv),
                                         _ => format!(".set({}.get(\"{}\"))", var_name, iv),
                                     };
                                    (inner, true)
                                } else {
                                    row_extraction_expr(&var_name, iv, &declared_type)
                                };
                                if is_set_call {
                                    push_logic_line(proc, format!("    {}{};", iv_java, extraction));
                                } else if !extraction.is_empty() {
                                    push_logic_line(proc, format!("    {} = {};", iv_java, extraction));
                                }
                            }
                            // Issue #192: zero rows must NULL every INTO target.
                            push_logic_line(proc, "} else {".to_string());
                            for iv in &into_var_names {
                                let (type_str, is_out) = resolve_var_type(proc, iv);
                                if is_primitive_java_type(type_str) {
                                    continue;
                                }
                                let iv_java = snake_to_camel(iv);
                                if is_out {
                                    push_logic_line(proc, format!("    {}.set(null);", iv_java));
                                } else {
                                    push_logic_line(proc, format!("    {} = null;", iv_java));
                                }
                            }
                            push_logic_line(proc, "}".to_string());
                        }
                    } else {
                        proc.dml_statements.push(DmlStatement {
                            sql_type: dml_type,
                            method_id: method_id.clone(),
                            sql_text: clean_sql,
                            result_type: Some("Map<String, Object>".to_string()),
                            ..Default::default()
                        });
                        let rv_name = next_result_var_name(proc);
                        push_logic_line(
                            proc,
                            format!("List<Map<String, Object>> {} = mapper.{}({});", rv_name, method_id, args),
                        );
                        proc.imports.insert("import java.util.List;".to_string());
                        proc.imports.insert("import java.util.Map;".to_string());
                    }
                } else {
                    proc.dml_statements.push(DmlStatement {
                        sql_type: dml_type,
                        method_id: method_id.clone(),
                        sql_text: clean_sql,
                        result_type: None,
                        ..Default::default()
                    });
                    push_logic_line(proc, format!("mapper.{}({});", method_id, args));
                }
            } else {
                let sql_trimmed = sql_text.trim();
                if let Some((var_name, java_type, default_java)) = try_parse_inline_var_decl(sql_trimmed, proc) {
                    proc.local_vars.insert(var_name.to_lowercase(), java_type.clone());
                    // Issue #192: only explicit `:= expr` initializers are
                    // recorded — a missing DEFAULT must fall through to
                    // `default_for_type` (NULL for numeric scalars), not a
                    // synthesized zero literal.
                    if let Some(default) = &default_java {
                        proc.local_var_defaults.insert(var_name.to_lowercase(), default.clone());
                    }
                } else {
                    push_logic_line(proc, format!("// SQL: {}", sql_text.replace('\n', " ")));
                }
            }
            Ok(())
        }
        PlStatement::SqlStatement { sql_text, statement, .. } => {
            process_sql_statement(statement, sql_text, proc, ctx);
            Ok(())
        }
        PlStatement::ForAll(forall) => {
            process_forall_stmt(&forall.node, proc, ctx);
            Ok(())
        }
        PlStatement::PipeRow { expression } => {
            let val = crate::expr::expr_to_java(expression, proc);
            push_logic_line(proc, format!("// PIPE ROW: {};", val));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn empty_proc() -> ProcedureInfo {
        ProcedureInfo::new("pkg.test".into(), "pkg".into(), "test".into())
    }

    fn empty_stmt_ctx() -> StatementContext<'static> {
        StatementContext {
            summaries: Box::leak(Box::new(HashMap::new())),
            dml_counter: HashMap::new(),
            dml_used_ids: HashSet::new(),
            sm_enum_name: None,
            sm_labels: HashSet::new(),
            debug: false,
            current_stmt_idx: 0,
            stmt_lines: Vec::new(),
            unresolved_calls: Vec::new(),
            pending_coll_elem_assign: None,
            coll_idx_counter: 0,
        }
    }

    #[test]
    fn test_for_range_counter_predeclared_reuses_method_var() {
        // fastaas ImportExcelService: `i` is declared (Integer) AND driven by a
        // WHILE before a numeric FOR loop. The FOR header must reuse the
        // method-level `i` (`for (i = ...)`) — javac forbids shadowing a local
        // with the for-init variable (`for (int i = ...)` after `Integer i`).
        let mut proc = empty_proc();
        proc.local_vars.insert("i".into(), "Integer".into());
        let mut ctx = empty_stmt_ctx();
        let stmt = ogsql_parser::ast::plpgsql::PlStatement::For(ogsql_parser::ast::Spanned {
            node: ogsql_parser::ast::plpgsql::PlForStmt {
                label: None,
                variable: "i".into(),
                kind: ogsql_parser::ast::plpgsql::PlForKind::Range {
                    low: ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(1)),
                    high: ogsql_parser::ast::Expr::ColumnRef(vec!["t_res".into(), "count".into()]),
                    step: None,
                    reverse: false,
                },
                body: vec![],
                end_label: None,
            },
            span: None,
        });
        process_statement(&stmt, &mut proc, &mut ctx).unwrap();
        let header = proc.java_logic_lines.iter().find(|l| l.starts_with("for ")).unwrap();
        assert!(
            !header.contains("for (int i = "),
            "pre-declared counter must not redeclare in for-header, got: {}",
            header
        );
        assert!(header.contains("for (i = 1;"), "pre-declared counter must reuse method var, got: {}", header);
        // The declared type must not be clobbered to primitive int.
        assert_eq!(proc.local_vars.get("i").map(|s| s.as_str()), Some("Integer"));
    }

    #[test]
    fn test_nested_range_for_same_counter_reuses_with_restore() {
        // Delivery checkDiff: an inner `FOR i` inside an outer `FOR i` must
        // not emit a second `for (int i = ...)` — javac rejects the shadow.
        // The inner loop reuses the outer counter bracketed by save/restore.
        use ogsql_parser::ast::plpgsql::{PlForKind, PlForStmt, PlStatement};
        use ogsql_parser::ast::{Expr, Literal, Spanned};
        let range = |body: Vec<PlStatement>| {
            PlStatement::For(Spanned::without_span(PlForStmt {
                label: None,
                variable: "i".into(),
                kind: PlForKind::Range {
                    low: Expr::Literal(Literal::Integer(1)),
                    high: Expr::Literal(Literal::Integer(3)),
                    step: None,
                    reverse: false,
                },
                body,
                end_label: None,
            }))
        };
        let mut proc = empty_proc();
        let mut ctx = empty_stmt_ctx();
        process_statement(&range(vec![range(vec![])]), &mut proc, &mut ctx).unwrap();
        let text = proc.java_logic_lines.join("\n");
        assert_eq!(text.matches("for (int i = ").count(), 1, "only the outer loop may declare int i:\n{}", text);
        assert!(text.contains("for (i = 1; i <= 3; i++)"), "inner loop reuses outer counter:\n{}", text);
        assert!(text.contains("__forSave"), "save/restore temporaries expected:\n{}", text);
    }

    #[test]
    fn test_expand_record_loop_var_dmls_rewrites_field_refs() {
        // Issue #144 batch5g: 记录型 cursor-FOR 循环体内 DML 的 `r.field`
        // 引用改写为 `#{r_field}` 占位符 + `(r_field, "Object")` extra_param，
        // sql_text 与 base_sql 同步改写；dml_start 之前的 DML 不受影响。
        let mut proc = empty_proc();
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Select,
            method_id: "selectY".into(),
            sql_text: "SELECT r_date.x FROM t".into(),
            ..Default::default()
        });
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Update,
            method_id: "updateX".into(),
            sql_text: "UPDATE t SET a = #{other} WHERE d = r_date.withdrawal_date AND e = r_date.cap_date".into(),
            base_sql: "UPDATE t SET a = ? WHERE d = r_date.withdrawal_date".into(),
            extra_params: vec![("other".into(), "String".into())],
            ..Default::default()
        });
        expand_record_loop_var_dmls(&mut proc, "r_date", "rDate", 1);
        let d = &proc.dml_statements[1];
        assert!(d.sql_text.contains("#{r_date_withdrawal_date}"), "sql_text: {}", d.sql_text);
        assert!(d.sql_text.contains("#{r_date_cap_date}"), "sql_text: {}", d.sql_text);
        assert!(d.base_sql.contains("#{r_date_withdrawal_date}"), "base_sql: {}", d.base_sql);
        assert!(d.extra_params.contains(&("r_date_withdrawal_date".to_string(), "Object".to_string())));
        assert!(d.extra_params.contains(&("r_date_cap_date".to_string(), "Object".to_string())));
        assert_eq!(
            proc.dot_access_exprs.get("r_date_withdrawal_date").map(|s| s.as_str()),
            Some("rDate.get(\"withdrawal_date\")")
        );
        // dml_start 之前的 DML 不得改写。
        assert!(proc.dml_statements[0].sql_text.contains("r_date.x"));
        assert!(proc.dml_statements[0].extra_params.is_empty());
    }

    #[test]
    fn test_expand_record_loop_var_dmls_bare_record_fallback() {
        // 整记录裸引用（SQL 文本中的裸 `r_date`，非 `r_date.field`）兜底登记
        // `(rDate, "Object")`；注意 `#{rDate}` 占位符形态在 Python 侧同样不
        // 触发兜底（bare 检查针对 snake 变量名）。
        let mut proc = empty_proc();
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "insertX".into(),
            sql_text: "INSERT INTO t (a) VALUES (r_date)".into(),
            ..Default::default()
        });
        expand_record_loop_var_dmls(&mut proc, "r_date", "rDate", 0);
        let d = &proc.dml_statements[0];
        assert!(d.extra_params.contains(&("rDate".to_string(), "Object".to_string())), "{:?}", d.extra_params);
    }

    #[test]
    fn test_process_null() {
        let mut proc = empty_proc();
        let mut ctx = empty_stmt_ctx();
        let stmt = ogsql_parser::ast::plpgsql::PlStatement::Null;
        process_statement(&stmt, &mut proc, &mut ctx).unwrap();
        assert!(proc.java_logic_lines.is_empty());
    }

    #[test]
    fn test_process_return_no_value() {
        let mut proc = empty_proc();
        let mut ctx = empty_stmt_ctx();
        let stmt = ogsql_parser::ast::plpgsql::PlStatement::Return { expression: None };
        process_statement(&stmt, &mut proc, &mut ctx).unwrap();
        assert_eq!(proc.java_logic_lines[0], "return;");
    }

    #[test]
    fn test_process_commit() {
        let mut proc = empty_proc();
        let mut ctx = empty_stmt_ctx();
        let stmt = ogsql_parser::ast::plpgsql::PlStatement::Commit { and_chain: false };
        process_statement(&stmt, &mut proc, &mut ctx).unwrap();
        assert_eq!(proc.java_logic_lines[0], "// COMMIT;");
    }

    #[test]
    fn test_dead_try_catch_commented_as_unit() {
        // A `try {` pushed into unreachable code is commented out; its
        // `} catch`/`}` must be commented too — a live `} catch` without a
        // `try` is a javac error (delivery postprocess had to repair this).
        let mut proc = empty_proc();
        proc.java_logic_lines.push("return 1;".to_string());
        push_logic_line(&mut proc, "try {".to_string());
        push_logic_line(&mut proc, "x = 1;".to_string());
        push_logic_line(&mut proc, "} catch (Exception __e1) {".to_string());
        push_logic_line(&mut proc, "y = 2;".to_string());
        push_logic_line(&mut proc, "}".to_string());
        assert_eq!(proc.java_logic_lines[0], "return 1;");
        assert!(
            proc.java_logic_lines[1..].iter().all(|l| l.trim_start().starts_with("//")),
            "dead try/catch must be commented as a unit:\n{}",
            proc.java_logic_lines.join("\n")
        );
    }

    #[test]
    fn test_live_try_keeps_catch_reachable() {
        // `try { return; <dead> } catch { <live> }`: the catch handler is a
        // reachable path — its `} catch` line matches the LIVE `try {` and
        // must stay live, as must the catch body.
        let mut proc = empty_proc();
        push_logic_line(&mut proc, "try {".to_string());
        push_logic_line(&mut proc, "return x;".to_string());
        push_logic_line(&mut proc, "dead_call();".to_string());
        push_logic_line(&mut proc, "} catch (Exception __e1) {".to_string());
        push_logic_line(&mut proc, "handle();".to_string());
        push_logic_line(&mut proc, "}".to_string());
        let lines = &proc.java_logic_lines;
        assert_eq!(lines[0], "try {");
        assert!(lines[1].starts_with("return"));
        assert!(lines[2].starts_with("// UNREACHABLE:"), "dead line commented:\n{}", lines.join("\n"));
        assert_eq!(lines[3], "} catch (Exception __e1) {", "catch of a live try stays live");
        assert_eq!(lines[5], "}", "try/catch close stays paired with the live try");
        // NOTE: the catch *body* reachability is governed by the pre-existing
        // is_unreachable_after_terminal analysis (a top-level `return` inside
        // try marks following lines unreachable) — unchanged by this fix.
    }

    #[test]
    fn test_dead_if_else_commented_as_unit() {
        // Same pairing for if/else inside dead code.
        let mut proc = empty_proc();
        proc.java_logic_lines.push("return 1;".to_string());
        push_logic_line(&mut proc, "if (c) {".to_string());
        push_logic_line(&mut proc, "x = 1;".to_string());
        push_logic_line(&mut proc, "} else {".to_string());
        push_logic_line(&mut proc, "y = 2;".to_string());
        push_logic_line(&mut proc, "}".to_string());
        assert_eq!(proc.java_logic_lines[0], "return 1;");
        assert!(
            proc.java_logic_lines[1..].iter().all(|l| l.trim_start().starts_with("//")),
            "dead if/else must be commented as a unit:\n{}",
            proc.java_logic_lines.join("\n")
        );
    }

    #[test]
    fn test_process_raise_exception() {
        use ogsql_parser::ast::Spanned;
        let mut proc = empty_proc();
        let mut ctx = empty_stmt_ctx();
        let stmt = ogsql_parser::ast::plpgsql::PlStatement::Raise(Spanned::without_span(
            ogsql_parser::ast::plpgsql::PlRaiseStmt {
                level: Some(ogsql_parser::ast::plpgsql::RaiseLevel::Exception),
                message: Some("test error".into()),
                params: Vec::new(),
                options: Vec::new(),
                condname: None,
                sqlstate: None,
            },
        ));
        process_statement(&stmt, &mut proc, &mut ctx).unwrap();
        assert!(proc.java_logic_lines[0].contains("throw new BusinessException"));
    }

    #[test]
    fn test_process_raise_notice() {
        use ogsql_parser::ast::Spanned;
        let mut proc = empty_proc();
        let mut ctx = empty_stmt_ctx();
        let stmt = ogsql_parser::ast::plpgsql::PlStatement::Raise(Spanned::without_span(
            ogsql_parser::ast::plpgsql::PlRaiseStmt {
                level: Some(ogsql_parser::ast::plpgsql::RaiseLevel::Notice),
                message: Some("info msg".into()),
                params: Vec::new(),
                options: Vec::new(),
                condname: None,
                sqlstate: None,
            },
        ));
        process_statement(&stmt, &mut proc, &mut ctx).unwrap();
        assert!(proc.java_logic_lines[0].contains("log.info"));
    }

    #[test]
    fn test_process_raise_application_error() {
        use ogsql_parser::ast::Spanned;
        let mut proc = empty_proc();
        let mut ctx = empty_stmt_ctx();
        let call = ogsql_parser::ast::plpgsql::PlProcedureCall {
            name: vec![ogsql_parser::ast::Ident::new("raise_application_error")],
            arguments: vec![
                ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(-20030)),
                ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String(
                    "p_mode must be REPLACE or SWAP".into(),
                )),
            ],
            builtin: None,
        };
        let stmt = ogsql_parser::ast::plpgsql::PlStatement::ProcedureCall(Spanned::without_span(call));
        process_statement(&stmt, &mut proc, &mut ctx).unwrap();
        assert_eq!(proc.java_logic_lines.len(), 1);
        assert!(proc.java_logic_lines[0].contains("throw new BusinessException"));
        assert!(proc.java_logic_lines[0].contains("p_mode must be REPLACE or SWAP"));
        assert!(ctx.unresolved_calls.is_empty());
    }

    // ── Issue #128-2: DML statement-id uniqueness across overloads ──

    #[test]
    fn test_dml_method_name_dedupes_against_package_used_ids() {
        // Two DMLs whose per-key counters render the same method_id (e.g. a
        // semantic-keyed `select{Table}` and a proc-name-keyed `select{Proc}`
        // that Pascal-case identically) must not share one MyBatis statement
        // id — the second gets the next free `_N` suffix.
        let mut ctx = empty_stmt_ctx();
        ctx.dml_used_ids.insert("selectMyProc".to_string());
        let id = dml_method_name("select", "my_proc", &mut ctx, None);
        assert_eq!(id, "selectMyProc_1", "collision must take next free suffix");
        assert!(ctx.dml_used_ids.contains("selectMyProc_1"));
        // A third distinct id keeps its own name.
        let id2 = dml_method_name("select", "other_proc", &mut ctx, None);
        assert_eq!(id2, "selectOtherProc");
    }

    // ── Issue #124: collection method procedure calls ──

    #[test]
    fn test_collection_delete_extend_trim_statements() {
        let mut proc = empty_proc();
        proc.local_vars.insert("v_coll".into(), "java.util.List<Long>".into());

        emit_collection_method_stmt("DELETE", "v_coll", &["2L".to_string()], &mut proc);
        assert!(
            proc.java_logic_lines.iter().any(|l| l.contains("vColl.remove((int)(long)(2L) - 1);")),
            "DELETE(i) → List.remove(i-1): {:?}",
            proc.java_logic_lines
        );

        proc.java_logic_lines.clear();
        emit_collection_method_stmt("EXTEND", "v_coll", &[], &mut proc);
        assert!(
            proc.java_logic_lines.iter().any(|l| l.contains("vColl.add(null);")),
            "EXTEND → add(null): {:?}",
            proc.java_logic_lines
        );

        proc.java_logic_lines.clear();
        emit_collection_method_stmt("TRIM", "v_coll", &[], &mut proc);
        assert!(
            proc.java_logic_lines.iter().any(|l| l.contains("vColl.remove(vColl.size() - 1)")),
            "TRIM → remove last: {:?}",
            proc.java_logic_lines
        );

        proc.java_logic_lines.clear();
        emit_collection_method_stmt("DELETE", "v_coll", &[], &mut proc);
        assert!(
            proc.java_logic_lines.iter().any(|l| l.contains("vColl.clear();")),
            "DELETE() → clear: {:?}",
            proc.java_logic_lines
        );
    }

    #[test]
    fn test_collection_delete_range_inclusive() {
        // Review #129 R1: Oracle DELETE(m,n) removes the closed 1-based
        // range m..n → Java subList(m-1, n) (end-exclusive).
        let mut proc = empty_proc();
        proc.local_vars.insert("v_coll".into(), "java.util.List<Long>".into());

        emit_collection_method_stmt("DELETE", "v_coll", &["2".to_string(), "3".to_string()], &mut proc);
        assert!(
            proc.java_logic_lines
                .iter()
                .any(|l| l.contains("vColl.subList((int)(long)(2) - 1, (int)(long)(3)).clear();")),
            "DELETE(2,3) → subList(1,3).clear(): {:?}",
            proc.java_logic_lines
        );
    }

    #[test]
    fn test_collection_field_assign_map_vs_scalar_elem() {
        // Review #129 §4: `coll(i).field := v` lowers to Map.put only when the
        // element type is record-like; scalar elements must not get the cast.
        use ogsql_parser::ast::plpgsql::PlStatement;
        use ogsql_parser::ast::Spanned;

        let mk_call = || {
            PlStatement::ProcedureCall(Spanned::without_span(ogsql_parser::ast::plpgsql::PlProcedureCall {
                name: vec![ogsql_parser::ast::Ident::new("v_tab")],
                arguments: vec![ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(1))],
                builtin: None,
            }))
        };

        // Record-element table → Map.put
        let mut proc = empty_proc();
        proc.local_vars.insert("v_tab".into(), "java.util.List<java.util.Map<String, Object>>".into());
        let mut ctx = empty_stmt_ctx();
        process_statement(&mk_call(), &mut proc, &mut ctx).unwrap();
        process_statement(&PlStatement::Sql(". item_id := 9".to_string()), &mut proc, &mut ctx).unwrap();
        assert!(
            proc.java_logic_lines.iter().any(|l| l.contains(".put(\"itemId\", 9)")),
            "record elem must emit Map.put: {:?}",
            proc.java_logic_lines
        );

        // Scalar-element table → comment, no uncompilable cast
        let mut proc2 = empty_proc();
        proc2.local_vars.insert("v_tab".into(), "java.util.List<String>".into());
        let mut ctx2 = empty_stmt_ctx();
        process_statement(&mk_call(), &mut proc2, &mut ctx2).unwrap();
        process_statement(&PlStatement::Sql(". item_id := 9".to_string()), &mut proc2, &mut ctx2).unwrap();
        assert!(
            proc2.java_logic_lines.iter().all(|l| !l.contains("Map<String, Object>)")),
            "scalar elem must not emit Map cast: {:?}",
            proc2.java_logic_lines
        );
        assert!(
            proc2.java_logic_lines.iter().any(|l| l.contains("//")),
            "scalar elem field write degrades to comment: {:?}",
            proc2.java_logic_lines
        );
    }

    #[test]
    fn test_extend_trim_n_append_remove_n() {
        // Review #129 P1-2: Oracle EXTEND(n)/TRIM(n) add/remove n elements,
        // they do NOT resize to length n.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_coll".into(), "java.util.List<Long>".into());

        emit_collection_method_stmt("EXTEND", "v_coll", &["3".to_string()], &mut proc);
        let line = proc.java_logic_lines.last().unwrap();
        assert!(
            line.contains("for (int _ext = 0; _ext < (int)(long)(3); _ext++)") && line.contains("vColl.add(null)"),
            "EXTEND(3) must append 3 nulls: {}",
            line
        );

        proc.java_logic_lines.clear();
        emit_collection_method_stmt("TRIM", "v_coll", &["2".to_string()], &mut proc);
        let line = proc.java_logic_lines.last().unwrap();
        assert!(
            line.contains("for (int _trim = 0; _trim < (int)(long)(2) && !vColl.isEmpty(); _trim++)")
                && line.contains("vColl.remove(vColl.size() - 1)"),
            "TRIM(2) must remove up to 2 tail elements: {}",
            line
        );
    }

    #[test]
    fn test_collection_element_assign_via_parser_split() {
        // Review #129 P1-3: ogsql-parser emits `v_coll(1) := v_i` as
        // ProcedureCall(v_coll,[1]) + Sql(":= v_i"); the pair must lower to
        // `vColl.set((int)(long)(1) - 1, vI);`.
        use ogsql_parser::ast::plpgsql::PlStatement;
        use ogsql_parser::ast::Spanned;
        let mut proc = empty_proc();
        proc.local_vars.insert("v_coll".into(), "java.util.List<Long>".into());
        proc.local_vars.insert("v_i".into(), "Long".into());
        let mut ctx = empty_stmt_ctx();

        let call = ogsql_parser::ast::plpgsql::PlProcedureCall {
            name: vec![ogsql_parser::ast::Ident::new("v_coll")],
            arguments: vec![ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(1))],
            builtin: None,
        };
        process_statement(&PlStatement::ProcedureCall(Spanned::without_span(call)), &mut proc, &mut ctx).unwrap();
        assert!(
            proc.java_logic_lines.is_empty(),
            "call half must be stashed, not emitted: {:?}",
            proc.java_logic_lines
        );

        process_statement(&PlStatement::Sql(":= v_i".to_string()), &mut proc, &mut ctx).unwrap();
        assert!(
            proc.java_logic_lines.iter().any(|l| l.contains("vColl.set((int)(long)(1) - 1,") && l.contains("vI")),
            "coll(i) := v must lower to List.set(i-1, v): {:?}",
            proc.java_logic_lines
        );
    }

    #[test]
    fn test_collection_element_assign_binds_nontrivial_index() {
        // Review #129 R4: `coll(i + 1) := v` must evaluate the index once —
        // the auto-extend while and set share a `final int` local instead of
        // inlining the expression twice.
        use ogsql_parser::ast::plpgsql::PlStatement;
        use ogsql_parser::ast::Spanned;
        let mut proc = empty_proc();
        proc.local_vars.insert("v_coll".into(), "java.util.List<Long>".into());
        proc.local_vars.insert("v_i".into(), "Long".into());
        let mut ctx = empty_stmt_ctx();

        let idx_expr = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(ogsql_parser::ast::Expr::PlVariable(vec!["v_i".into()])),
            op: "+".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(1))),
        };
        let call = ogsql_parser::ast::plpgsql::PlProcedureCall {
            name: vec![ogsql_parser::ast::Ident::new("v_coll")],
            arguments: vec![idx_expr],
            builtin: None,
        };
        process_statement(&PlStatement::ProcedureCall(Spanned::without_span(call)), &mut proc, &mut ctx).unwrap();
        process_statement(&PlStatement::Sql(":= v_i".to_string()), &mut proc, &mut ctx).unwrap();

        let lines = &proc.java_logic_lines;
        assert!(
            lines.iter().any(|l| l.starts_with("final int _collIdx")),
            "non-trivial idx must be bound once: {:?}",
            lines
        );
        assert!(
            lines.iter().any(|l| l.contains("while (vColl.size() < _collIdx")),
            "while must reference the bound local: {:?}",
            lines
        );
        assert!(lines.iter().any(|l| l.contains(".set(_collIdx")), "set must reference the bound local: {:?}", lines);
        // The raw index expression must not appear twice.
        let idx_occurrences = lines.iter().filter(|l| l.contains("vI") && l.contains("+ 1")).count();
        assert!(idx_occurrences <= 1, "index expr must be evaluated once, got {} lines: {:?}", idx_occurrences, lines);
    }

    fn str_param(name: &str) -> crate::types::Parameter {
        crate::types::Parameter {
            name: name.into(),
            java_type: "String".into(),
            sql_type: "varchar2".into(),
            mode: Some(crate::types::ParamMode::In),
            default_value: None,
        }
    }

    #[test]
    fn test_issue136c_cross_pkg_overload_out_arg_is_unwrapped() {
        // pkg_c_callee.prc_log has 3- and 6-param overloads; the caller passes
        // its own OUT param p_code into the 6-param IN slot. The emitted call
        // must dereference the AtomicReference (`.get()`), not pass it bare.
        let mut proc = ProcedureInfo::new("pkg_c_caller.prc_caller".into(), "pkg_c_caller".into(), "prc_caller".into());
        proc.parameters.push(crate::types::Parameter {
            name: "p_code".into(),
            java_type: "String".into(),
            sql_type: "varchar2".into(),
            mode: Some(crate::types::ParamMode::Out),
            default_value: None,
        });

        let overload = |n: usize| crate::types::ProcedureSummary {
            name: "prc_log".into(),
            proc_name: "prc_log".into(),
            package: "pkg_c_callee".into(),
            is_function: false,
            return_type: None,
            parameters: (0..n).map(|i| str_param(&format!("p_{}", (b'a' + i as u8) as char))).collect(),
            service_calls: Vec::new(),
        };
        let mut summaries: HashMap<String, crate::types::PackageSummary> = HashMap::new();
        summaries.insert(
            "pkg_c_callee".into(),
            crate::types::PackageSummary {
                name: "pkg_c_callee".into(),
                java_package: "com.example".into(),
                procedures: vec![overload(3), overload(6)],
                package_vars: HashMap::new(),
            },
        );
        let mut ctx = empty_stmt_ctx();
        ctx.summaries = Box::leak(Box::new(summaries));

        let lit = |s: &str| ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String(s.into()));
        let call = ogsql_parser::ast::plpgsql::PlProcedureCall {
            name: vec![ogsql_parser::ast::Ident::new("pkg_c_callee"), ogsql_parser::ast::Ident::new("prc_log")],
            arguments: vec![
                lit("proc"),
                lit("1"),
                lit("info"),
                lit("4"),
                ogsql_parser::ast::Expr::PlVariable(vec!["p_code".into()]),
                lit(""),
            ],
            builtin: None,
        };
        process_statement(
            &ogsql_parser::ast::plpgsql::PlStatement::ProcedureCall(ogsql_parser::ast::Spanned::without_span(call)),
            &mut proc,
            &mut ctx,
        )
        .unwrap();

        let line =
            proc.java_logic_lines.iter().find(|l| l.contains("prcLog(")).expect("cross-package call must be emitted");
        assert!(line.contains("pCode.get()"), "OUT param passed to IN slot must be dereferenced, got: {}", line);
        assert!(
            !line.contains("pCode,") && !line.contains("pCode)"),
            "bare AtomicReference must not be passed, got: {}",
            line
        );
    }

    fn parse_select_stmt(sql: &str) -> ogsql_parser::ast::Statement {
        // SELECT ... INTO is PL/pgSQL syntax — the parser only accepts it
        // with pl_into_mode enabled (as inside a procedure body).
        let tokens = ogsql_parser::Tokenizer::new(sql).tokenize().unwrap();
        let mut parser = ogsql_parser::Parser::new(tokens);
        parser.set_pl_into_mode(true);
        let stmts = parser.parse();
        assert!(!parser.has_errors(), "parse errors for `{}`: {:?}", sql, parser.errors());
        stmts
            .into_iter()
            .find(|s| matches!(s, ogsql_parser::ast::Statement::Select(_)))
            .expect("expected a SELECT statement")
    }

    #[test]
    fn test_issue192_select_into_zero_row_nulls_bigdecimal_target() {
        // Issue #192: scalar SELECT INTO must assign NULL when the mapper
        // returns null (zero rows) — previously the `if (_strResult != null)`
        // guard skipped the assignment and the var kept its initial
        // BigDecimal.ZERO.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_x".into(), "java.math.BigDecimal".into());
        let mut ctx = empty_stmt_ctx();
        let sql = "SELECT amount INTO v_x FROM t_account WHERE id = 1";
        let stmt = parse_select_stmt(sql);
        process_sql_statement(&stmt, sql, &mut proc, &mut ctx);
        let text = proc.java_logic_lines.join("\n");
        assert!(text.contains("vX = null"), "zero-row SELECT INTO must null the target:\n{}", text);
    }

    #[test]
    fn test_issue192_select_into_zero_row_string_target_not_null_string() {
        // Issue #192: `String.valueOf(mapper...)` turned a zero-row null into
        // the literal string "null" — the target must become real NULL.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_s".into(), "String".into());
        let mut ctx = empty_stmt_ctx();
        let sql = "SELECT name INTO v_s FROM t_account WHERE id = 1";
        let stmt = parse_select_stmt(sql);
        process_sql_statement(&stmt, sql, &mut proc, &mut ctx);
        let text = proc.java_logic_lines.join("\n");
        assert!(
            text.contains("vS = (_strResult == null) ? null : String.valueOf(_strResult)"),
            "String target must preserve NULL on zero rows:\n{}",
            text
        );
        assert!(
            !text.contains("String.valueOf(mapper."),
            "mapper result must not be stringified unconditionally:\n{}",
            text
        );
    }

    #[test]
    fn test_issue192_select_into_multi_target_zero_row_nulls_all() {
        // Issue #192: multi-target SELECT INTO wrapped extraction in
        // `if (row != null)` with no else — zero rows left every target at
        // its initial value, and null/missing columns degraded to
        // BigDecimal.ZERO / 0L / 0.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_x".into(), "java.math.BigDecimal".into());
        proc.local_vars.insert("v_n".into(), "Long".into());
        let mut ctx = empty_stmt_ctx();
        let sql = "SELECT amount, qty INTO v_x, v_n FROM t_account";
        let stmt = parse_select_stmt(sql);
        process_sql_statement(&stmt, sql, &mut proc, &mut ctx);
        let text = proc.java_logic_lines.join("\n");
        assert!(text.contains("vX = null"), "zero-row must null BigDecimal target:\n{}", text);
        assert!(text.contains("vN = null"), "zero-row must null Long target:\n{}", text);
        assert!(!text.contains("BigDecimal.ZERO"), "null/missing column must not degrade to ZERO:\n{}", text);
        assert!(!text.contains(": 0L)"), "null/missing column must not degrade to 0L:\n{}", text);
    }

    fn parse_execute_into(var: &str, declared_type: &str) -> String {
        // `EXECUTE IMMEDIATE '<select>' INTO <var>` — parsed_query carries
        // the static SELECT; into_targets names the PL variable.
        let mut proc = empty_proc();
        proc.local_vars.insert(var.to_lowercase(), declared_type.to_string());
        let mut ctx = empty_stmt_ctx();
        let query = parse_select_stmt("SELECT amount FROM t_account WHERE id = 1");
        let exec = ogsql_parser::ast::plpgsql::PlExecuteStmt {
            immediate: true,
            string_expr: ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String(
                "SELECT amount FROM t_account WHERE id = 1".into(),
            )),
            into_targets: vec![ogsql_parser::ast::Expr::PlVariable(vec![ogsql_parser::ast::Ident::new(var)])],
            using_args: Vec::new(),
            parsed_query: Some(Box::new(query)),
        };
        process_execute_stmt(&exec, &mut proc, &mut ctx);
        proc.java_logic_lines.join("\n")
    }

    #[test]
    fn test_issue192_execute_immediate_single_into_zero_row_nulls_boxed() {
        // Issue #192 round 2: single-target EXECUTE IMMEDIATE ... INTO kept
        // the old value on zero rows (`if (_row != null)` with no else) or
        // degraded to 0 (`? 1 : 0`) — boxed targets must become NULL.
        let text = parse_execute_into("v_n", "Long");
        assert!(text.contains("vN = (_row != null ? 1L : null)"), "got:\n{}", text);
        let text = parse_execute_into("v_i", "Integer");
        assert!(text.contains("vI = (_row != null ? 1 : null)"), "got:\n{}", text);
    }

    #[test]
    fn test_issue192_execute_immediate_single_into_primitive_keeps_zero() {
        // Primitive int/long targets cannot hold NULL — the zero-row value
        // stays 0 (documented limitation, same as declarations).
        let text = parse_execute_into("v_c", "int");
        assert!(text.contains("vC = (_row != null ? 1 : 0)"), "got:\n{}", text);
    }

    #[test]
    fn test_issue192_execute_immediate_single_into_map_target_nulls() {
        let text = parse_execute_into("v_m", "Map<String, Object>");
        assert!(text.contains("else { vM = null; }"), "got:\n{}", text);
    }
}
