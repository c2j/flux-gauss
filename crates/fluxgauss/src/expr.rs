use crate::naming::snake_to_camel;
use crate::types::{GlobalFnEntry, ProcedureInfo};

fn flatten_comment(text: &str) -> String {
    text.replace("/*", "").replace("*/", "")
}

pub(crate) fn is_nullish_java_expr(expr: &str) -> bool {
    let t = expr.trim();
    if t == "null" {
        return true;
    }
    t.ends_with("null") && t.contains("/*") && !t.starts_with('"')
}

/// SQL three-valued logic: `expr = NULL`, `expr != NULL`, `expr <> NULL`
/// and ordering comparisons against NULL are UNKNOWN — never TRUE — for
/// every operand type, primitive or boxed. In IF/WHILE condition context
/// UNKNOWN behaves as false, so the comparison folds to `false`. A
/// `/* TOBEFIX */` marker on either operand is preserved so unresolved-name
/// diagnostics stay visible (issue #136 batch-4 F5).
fn null_comparison_result(l: &str, r: &str) -> String {
    for side in [l, r] {
        if let Some(start) = side.find("/* TOBEFIX") {
            if let Some(end) = side[start..].find("*/") {
                return format!("{} false", &side[start..start + end + 2]);
            }
        }
    }
    "false".to_string()
}

/// True when the Java expression can never evaluate to `null` — primitive
/// unboxing calls, `Math.*`, `String.valueOf`, `parse*`, literals, and
/// non-null boxed factories. Used to fold `IS [NOT] NULL` on operands where
/// `expr == null` would not compile (primitive `double`/`int`/`long`).
fn expr_never_null_java(expr: &str, proc: &ProcedureInfo) -> bool {
    let t = expr.trim();
    if t.is_empty() || t == "null" {
        return false;
    }
    // A parenthesised top-level ternary (`(x == null ? null : new BigDecimal(x))`)
    // can still yield null — strip the wrapping parens before probing for `?`.
    if has_top_level_question(strip_outer_parens_all(t)) {
        return false;
    }
    if t == "true" || t == "false" || t.starts_with('"') || t.starts_with('\'') {
        return true;
    }
    {
        // Numeric literals, optionally `L`/`l`-suffixed (`2L`, `-3.5`) —
        // primitives, never null.
        let digits = t.strip_suffix(&['L', 'l'][..]).unwrap_or(t);
        if !digits.is_empty()
            && digits.chars().all(|c| c.is_ascii_digit() || c == '-' || c == '+' || c == '.')
            && digits.chars().any(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    for m in [
        ".doubleValue()",
        ".intValue()",
        ".longValue()",
        ".floatValue()",
        ".shortValue()",
        ".byteValue()",
        ".compareTo(",
        ".length()",
        ".size()",
        ".indexOf(",
        "parseLong",
        "parseInt",
        "parseDouble",
        "parseFloat",
        "String.valueOf(",
        ".concat(",
        ".toString()",
        "Math.",
        "new java.math.BigDecimal",
        "BigDecimal.valueOf",
        "Long.valueOf",
        "Integer.valueOf",
        "Double.valueOf",
        "String.format",
        "new java.lang.String",
    ] {
        if t.contains(m) {
            return true;
        }
    }
    if is_bare_identifier(t) {
        if let Some(ty) = resolve_var_java_type(t, proc) {
            return matches!(ty.as_str(), "int" | "long" | "short" | "byte" | "double" | "float" | "boolean");
        }
    }
    false
}

/// True when `?` appears at bracket depth 0 outside string/char literals —
/// i.e. the expression IS a top-level ternary whose `!= null` guard would
/// bind incorrectly. Nested `cond ? a : b` inside parens is safe.
fn has_top_level_question(t: &str) -> bool {
    let bytes = t.as_bytes();
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] == q {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                i += 1;
            }
            b'?' if depth == 0 => return true,
            _ => i += 1,
        }
    }
    false
}

/// Split a top-level ternary `cond ? then : else` into its three parts.
/// Returns None when `t` has no top-level `?`/`:` pair. Bracket depth and
/// string/char literals are respected (same scanning rules as
/// `has_top_level_question`).
fn split_top_level_ternary(t: &str) -> Option<(&str, &str, &str)> {
    let bytes = t.as_bytes();
    let mut depth = 0i32;
    let mut qmark = None;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] == q {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                i += 1;
            }
            b'?' if depth == 0 && qmark.is_none() => {
                qmark = Some(i);
                i += 1;
            }
            b':' if depth == 0 => {
                let q = qmark?;
                return Some((t[..q].trim(), t[q + 1..i].trim(), t[i + 1..].trim()));
            }
            _ => i += 1,
        }
    }
    None
}

/// True when a `.get(` call appears at paren depth 0 — i.e. the top-level
/// producer of the expression is a map/record `.get(` deref. A bare
/// `contains(".get(")` misfires when `.get(` only occurs inside call
/// arguments (e.g. `this.f(vEmp.get("k"))`), wrapping the whole call in
/// `((Number) call).longValue()` which NPEs on null returns.
fn dot_get_at_top_level(s: &str) -> bool {
    // See through fully-wrapping parens: `((x.get(k)))` still has `.get(`
    // as its top-level producer.
    let s = strip_outer_parens_all(s);
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] == q {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                i += 1;
            }
            b'.' => {
                if depth == 0 && (s[i..].starts_with(".get(") || s[i..].starts_with(".getOrDefault(")) {
                    return true;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    false
}

/// Strip ALL redundant outer-paren layers: `(((a ? b : c)))` -> `a ? b : c`.
/// Ternary detection needs this — a single strip can leave the `?` nested
/// inside remaining parens where depth tracking misses it.
fn strip_outer_parens_all(t: &str) -> &str {
    let mut s = t.trim();
    loop {
        let inner = strip_outer_parens(s);
        if inner.len() == s.len() {
            return s;
        }
        s = inner;
    }
}

/// Strip one layer of wrapping parentheses when they enclose the whole
/// expression (`(null)` -> `null`), ignoring parens inside literals is not
/// attempted — callers pass generated code where this is rare.
fn strip_outer_parens(t: &str) -> &str {
    let t = t.trim();
    if !t.starts_with('(') || !t.ends_with(')') {
        return t;
    }
    let mut depth = 0i32;
    for (i, c) in t.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 && i + 1 != t.len() {
                    return t;
                }
            }
            _ => {}
        }
    }
    if depth == 0 {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

/// Issue #153: `fluxgaussUnresolvedFn` is generic `<T>` — Java binary
/// operators need a concrete operand type and `T` erases to `Object`, so
/// `u() * 1.2` / `u() < 5` do not compile. The stub throws
/// unconditionally, so any compilable coercion preserves semantics; use a
/// `(double)` cast in numeric/comparison operator contexts.
fn unresolved_stub_numeric(expr: &str) -> String {
    if expr.contains("fluxgaussUnresolvedFn(") && !expr.trim_start().starts_with("(long)") {
        // `(long)` (not `(double)`): downstream `Long.valueOf(...)` has a
        // long overload but no double one; both compile everywhere else.
        format!("(long) ({})", expr)
    } else {
        expr.to_string()
    }
}

/// Operand prep for the `_and3`/`_or3`/`_not3` three-valued-logic helpers
/// (issue #192 round 3). SQL NULL is not a Java boolean primitive — the
/// helpers take `Boolean` params so primitive operands autobox and NULL
/// operands stay NULL; only generic unresolved fns need a `(Boolean)`
/// cast to type correctly.
fn logic_operand_java(expr: &str) -> String {
    // Issue #144 batch5 (Python `&&`/`||` 分支对偶): `_unsupportedScalarSublink`
    // 是泛型 `<T> T`，在布尔上下文推断为 Object 不合法 —— cast Boolean 定型
    // （反正必抛 UnsupportedOperationException）。
    // Issue #153: `fluxgaussUnresolvedFn` 同为泛型 `<T> T`，同法定型。
    let e = if (expr.contains("_unsupportedScalarSublink(") || expr.contains("fluxgaussUnresolvedFn("))
        && !expr.trim_start().starts_with("(Boolean)")
    {
        // Parens are required: `(Boolean) a == b` would bind the cast to `a`
        // only — the whole operand expression must be the cast target.
        format!("(Boolean) ({})", expr)
    } else {
        expr.to_string()
    };
    // NULL literals and nullable Boolean exprs pass through untouched so
    // `_and3`/`_or3`/`_not3` see SQL NULL — folding to `false` here would
    // destroy three-valued logic in value position (issue #192 round 3).
    e
}

fn as_double_expr(expr: &str) -> String {
    let t = expr.trim();
    if is_nullish_java_expr(t) {
        return "0.0".to_string();
    }
    // Issue #192: primitive-double contexts (`Math.*`, `^`) cannot yield
    // NULL — keep the documented nullish→0 compromise by converting only
    // the ternary's value branch.
    let stripped = strip_outer_parens_all(t);
    if has_top_level_question(stripped) {
        if let Some((cond, then, els)) = split_top_level_ternary(stripped) {
            if then == "null" {
                return format!("({} ? 0.0 : ({}))", cond, as_double_expr(els));
            }
            if els == "null" {
                return format!("({} ? ({}) : 0.0)", cond, as_double_expr(then));
            }
        }
    }
    if t.parse::<f64>().is_ok() {
        return t.to_string();
    }
    if t.ends_with(".doubleValue()") || t.starts_with("Math.") {
        return t.to_string();
    }
    if t.contains("BigDecimal")
        || t.contains(".divide(")
        || t.contains(".multiply(")
        || t.contains(".add(")
        || t.contains(".subtract(")
        || t.contains(".setScale(")
    {
        return format!("({}).doubleValue()", t);
    }
    if t.contains(".get(") {
        return format!("((Number) java.util.Objects.requireNonNullElse({}, 0)).doubleValue()", t);
    }
    format!("Double.parseDouble(String.valueOf({}))", t)
}

fn parse_string_math_arg(expr: &str, proc: &ProcedureInfo) -> String {
    if expr.contains(".get(")
        || resolve_var_java_type(expr, proc).as_deref() == Some("String")
        || resolve_var_java_type(expr, proc).as_deref() == Some("Object")
    {
        as_double_expr(expr)
    } else {
        expr.to_string()
    }
}

pub fn expr_to_java(expr: &ogsql_parser::ast::Expr, proc: &ProcedureInfo) -> String {
    expr_to_java_impl(expr, proc)
}

pub fn bool_expr_to_java(expr: &ogsql_parser::ast::Expr, proc: &ProcedureInfo) -> String {
    let val = expr_to_java(expr, proc);
    // Issue #145 B5e: 未解析函数/名称在条件上下文被硬编码 false/0/null，
    // 受守卫分支永久不可达。保留 TOBEFIX 标记但按 fail-open 置 true，
    // 让分支保持可达、缺陷仍在报告中可见。
    if val.contains("TOBEFIX") {
        // `*/ false` 只来自 null_comparison_result（SQL `x = NULL` 三值逻辑
        // → UNKNOWN→false），与 Python `_sqlEq3(null, x)` → false 一致，
        // 不得翻转——翻转会让 `regexp_substr(...) = p` 这类守卫恒真、
        // 进入 Python 永远不会进入的分支（formatValue DecimalFormat IAE）。
        let t = val.trim_end();
        for suffix in ["null", "0"] {
            if let Some(prefix) = t.strip_suffix(suffix) {
                // 仅当字面量紧跟在注释标记之后（`/* TOBEFIX */ <lit>`）才改写，
                // 避免误伤表达式内部恰好以这些后缀结尾的形态。
                if prefix.trim_end().ends_with("*/") {
                    return format!("{} true", prefix.trim_end());
                }
            }
        }
    }
    // Issue #153: the unresolved-fn stub is generic `<T>` — in boolean
    // condition context it must be cast to Boolean (it throws anyway).
    if val.contains("fluxgaussUnresolvedFn(") && !val.trim_start().starts_with("(Boolean)") {
        // Parens required — the cast must cover the whole condition expr,
        // not just its first operand (`(Boolean) a < b` binds to `a`).
        return format!("(Boolean) ({})", val);
    }
    if is_nullish_java_expr(&val) {
        "/* unhandled */ false".into()
    } else {
        // M5 (#114 review): a promoted local var used as a boolean condition is
        // an AtomicReference — deref before evaluating (bare ref is always non-null).
        let val = maybe_deref_promoted(&val, proc);
        // Issue #192 round 2: boxed `Boolean` vars and NULL-propagating
        // comparisons yield `null` — `if (null)` would NPE on unbox. SQL
        // treats UNKNOWN as false, so guard with `Boolean.TRUE.equals`.
        if java_condition_may_be_null(&val, proc) {
            format!("Boolean.TRUE.equals({})", val)
        } else {
            val
        }
    }
}

pub fn assignment_to_java(
    target: &ogsql_parser::ast::Expr,
    value: &ogsql_parser::ast::Expr,
    proc: &ProcedureInfo,
) -> String {
    let target_name = get_column_ref_name(target);
    if let Some(ref_name) = &target_name {
        // Check if it's a dotted reference like rec.field_name
        if ref_name.contains('.') {
            let parts: Vec<&str> = ref_name.splitn(2, '.').collect();
            let base = parts[0];
            let field = parts[1];
            let base_camel = snake_to_camel(base);
            let field_camel = snake_to_camel(field);

            // composite_type_shims: array-typed record fields are parallel
            // java.util.List slots — `f := f || e` appends, `'{}'` re-seats
            // an empty list, anything else is a typed put.
            if let Some(list_ty) = record_field_java_type(proc, base, field).filter(|t| t.contains("List<")) {
                return composite_list_assign(base, field, &list_ty, value, proc);
            }

            // Issue #177: map-ADT carriers (`AtomicReference` OUT params /
            // OUT-promoted locals) must receive the REFERENCE, not
            // `.get()` — `_adItem` lazily seeds a null referent, while
            // `ref.get().put(...)` NPEs. Covers `p_map.k := v` on
            // `map_object` IN OUT params and promoted locals alike.
            let is_ad_carrier = is_out_param(base, proc)
                || proc.out_local_vars.contains_key(&base.to_lowercase())
                || proc
                    .local_vars
                    .get(&base.to_lowercase())
                    .is_some_and(|t| t.trim_start().starts_with("AtomicReference<"))
                || has_pending_out_promotion(&base_camel);
            if is_ad_carrier {
                let val = expr_to_java(value, proc);
                return format!("_adItem({}, _strOrNull(\"{}\"), {});", base_camel, field_camel, val);
            }

            if is_out_param(base, proc) {
                let val = expr_to_java(value, proc);
                return format!("{}.get().put(\"{}\", {});", base_camel, field_camel, val);
            }

            let base_type = proc.local_vars.get(&base.to_lowercase()).map(|s| s.as_str()).unwrap_or("");
            if base_type.contains("Map") {
                let val = expr_to_java(value, proc);
                return format!("{}.put(\"{}\", {});", base_camel, field_camel, val);
            }

            if base_type == "Object" || base_type.is_empty() {
                // Issue #136 corpus: `known_pkg.var := v` — a cross-package
                // package-var WRITE. Emit `<pkg>Service.<var> = v` (the field
                // is marked `public` by mark_externally_shared_vars); writes
                // to `final` (constant) vars degrade to a comment.
                if base_type.is_empty() {
                    if let Some((access, var_info)) = cross_pkg_var_info(proc, base, field) {
                        let val = expr_to_java(value, proc);
                        if var_info.is_constant {
                            return format!(
                                "// {} := <value> — cross-package constant package var (issue #136)",
                                ref_name
                            );
                        }
                        return format!("{} = {};", access, val);
                    }
                }
                let val = expr_to_java(value, proc);
                return format!("((java.util.Map<String, Object>) {}).put(\"{}\", {});", base_camel, field_camel, val);
            }
        }

        let camel = snake_to_camel(ref_name);
        // Issue #136-B: OUT refcursor params are promoted to a `List` return
        // value and removed from the method signature — residual references
        // (e.g. the exception-branch `p_result := NULL`) must not emit
        // `.set()` on a variable that no longer exists. Degrade to a comment.
        if proc.parameters.iter().any(|p| {
            p.is_out()
                && p.is_refcursor()
                && p.name.to_lowercase().replace('_', "") == ref_name.to_lowercase().replace('_', "")
        }) {
            return format!("// {} := <value> — refcursor OUT param promoted to List return (issue #136)", ref_name);
        }
        if is_out_param(ref_name, proc) {
            let val = expr_to_java(value, proc);
            let param = proc.parameters.iter().find(|p| {
                let base = if ref_name.contains('.') { ref_name.split('.').next().unwrap() } else { ref_name };
                p.name == base && p.is_out()
            });
            let coerced = if let Some(p) = param {
                let ptype = p.java_type.trim();
                if ptype == "String" && !val.starts_with('"') && val != "null" && !is_nullish_java_expr(&val) {
                    format!("String.valueOf({})", val)
                } else if ptype == "Long" && val.starts_with('"') {
                    format!("Long.valueOf({})", val)
                } else if ptype == "Long" && val.chars().all(|c| c.is_ascii_digit()) {
                    format!("Long.valueOf({})", java_int_lit(&val))
                } else if ptype == "Long" && produces_double_top(&val) {
                    // Top-level double producer (Math.round/Math.pow chains)
                    // cannot dereference `.longValue()` — narrow with (long).
                    format!("(long)({})", val)
                } else if ptype == "Long" && (val.contains("BigDecimal") || val.contains("java.math.BigDecimal")) {
                    format!("({}).longValue()", val)
                } else if ptype == "Long" {
                    // `.set(123)` / `.set((-1))` — a bare int literal cannot
                    // widen+box to Long in one method-invocation step; emit an
                    // explicit long literal instead.
                    if let Some(lit) = int_literal_digits(&val) {
                        format!("({}L)", lit)
                    } else {
                        let trimmed = val.trim();
                        let matched = proc.local_vars.iter().any(|(k, t)| {
                            k.to_lowercase().replace("_", "") == trimmed.to_lowercase().replace("_", "")
                                && t.contains("BigDecimal")
                        });
                        if matched {
                            format!("({}).longValue()", val)
                        } else {
                            coerce_arg_to_type(&val, "Long", proc)
                        }
                    }
                } else if ptype == "java.math.BigDecimal" {
                    if val.starts_with("String.valueOf(") {
                        let inner = val.trim_start_matches("String.valueOf(").trim_end_matches(')');
                        format!("((java.math.BigDecimal) {})", inner)
                    } else if val.starts_with("(-") && val.ends_with(')') {
                        // Negative numeric literal: (-1) → BigDecimal.valueOf(-1L)
                        let inner = val.trim_start_matches("(-").trim_end_matches(')');
                        if inner.chars().all(|c| c.is_ascii_digit()) {
                            format!("java.math.BigDecimal.valueOf(-{}L)", inner)
                        } else {
                            val
                        }
                    } else if val.chars().all(|c| c.is_ascii_digit()) {
                        format!("java.math.BigDecimal.valueOf({}L)", val)
                    } else if produces_double(&val) {
                        format!("java.math.BigDecimal.valueOf({})", val)
                    } else {
                        // Long/int-producing args (`Long.parseLong`, Long vars)
                        // have no direct BigDecimal conversion — route through
                        // the standard coercion matrix (valueOf(long) etc.).
                        coerce_for_type(&val, Some("java.math.BigDecimal"), proc)
                    }
                } else if ptype == "Integer" || ptype == "int" {
                    // Narrow long-producing expressions to int; plain int literals
                    // autobox fine and must stay unchanged. (#114 review minor 9):
                    // `contains("0L")` also matches 100L/1000L — match the exact
                    // `0L` literal token instead; and don't re-narrow a value that
                    // already went through .intValue().
                    if is_long_literal(&val)
                        || val.contains(".longValue()")
                        || val.contains("Long.parseLong")
                        || val.contains(".doubleValue()")
                    {
                        format!("((Number)({})).intValue()", val)
                    } else {
                        val
                    }
                } else if !ptype.is_empty() && ptype != "Object" && ptype != "String" {
                    if val.starts_with("String.valueOf(") {
                        let inner = val.trim_start_matches("String.valueOf(").trim_end_matches(')');
                        format!("(({}) {})", ptype, inner)
                    } else {
                        val
                    }
                } else {
                    val
                }
            } else {
                val
            };
            return format!("{}.set({});", camel, coerced);
        }
        let mut var_type = proc
            .local_vars
            .get(&ref_name.to_lowercase())
            .cloned()
            .or_else(|| {
                // local_vars keys are not always snake_case — fall back to a
                // normalized comparison so `v_serial_no` still finds `vSerialNo`.
                let ref_cmp = ref_name.to_lowercase().replace("_", "");
                proc.local_vars
                    .iter()
                    .find(|(k, _)| k.to_lowercase().replace("_", "") == ref_cmp)
                    .map(|(_, t)| t.clone())
            })
            .or_else(|| {
                let ref_lower = ref_name.to_lowercase().replace("_", "");
                proc.package_vars
                    .iter()
                    .find(|(k, _)| k.to_lowercase().replace("_", "") == ref_lower)
                    .map(|(_, vi)| vi.java_type.clone())
            });
        // Check if promoted to AtomicReference<> by out_local_vars (OUT-arg usage)
        let ref_lower_no_underscore = ref_name.to_lowercase().replace("_", "");
        if let Some((_, inner_type)) =
            proc.out_local_vars.iter().find(|(k, _)| k.to_lowercase().replace("_", "") == ref_lower_no_underscore)
        {
            var_type = Some(format!("AtomicReference<{}>", inner_type));
        }
        let mut val = expr_to_java(value, proc);
        // M5 (#114 review): a promoted local var on the RHS is an AtomicReference —
        // deref to the value before assignment/.set(), or javac fails on the type.
        val = maybe_deref_promoted(&val, proc);
        // Local vars promoted to AtomicReference for OUT-arg usage need .set()
        if let Some(vt) = &var_type {
            if vt.contains("AtomicReference<") {
                let inner_type = vt.trim_start_matches("AtomicReference<").trim_end_matches('>');
                let coerced = if (inner_type == "Integer" || inner_type == "int")
                    && (val.contains(".longValue()") || is_long_literal(&val))
                {
                    format!("((Number)({})).intValue()", val)
                } else {
                    coerce_for_type(&val, Some(inner_type), proc)
                };
                return format!("{}.set({});", camel, coerced);
            }
        }
        let skip_coerce = var_type.as_ref().is_some_and(|t| t.contains("BigDecimal")) && is_bigdecimal_var(&val, proc);
        if !skip_coerce {
            val = coerce_for_type(&val, var_type.as_deref(), proc);
        }
        return format!("{} = {};", camel, val);
    }
    let var = expr_to_java(target, proc);
    let mut val = expr_to_java(value, proc);
    // M5 (#114 review): a promoted local var on the RHS is an AtomicReference —
    // deref to the value before plain assignment, or javac fails on the type.
    val = maybe_deref_promoted(&val, proc);
    format!("{} = {};", var, val)
}

/// Integer literal possibly wrapped in one pair of parens: `123`, `(-1)`,
/// `(123)`. Returns the signed digits, or None for anything else.
fn int_literal_digits(expr: &str) -> Option<String> {
    let t = expr.trim();
    let inner = t
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .map(str::trim)
        .filter(|_| t.starts_with('(') && t.ends_with(')'))
        .unwrap_or(t);
    let digits = inner.strip_prefix('-').unwrap_or(inner);
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        Some(inner.to_string())
    } else {
        None
    }
}

/// Render a Java integer literal with an `L` suffix when it exceeds the
/// `int` range (2^31-1). Unsuffixed literals are `int`-typed per JLS 3.10.1,
/// so `BigDecimal.valueOf(99999999999)` fails to compile — needs `...L`.
pub(crate) fn java_int_lit(digits: &str) -> String {
    let trimmed = digits.trim();
    if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(v) = trimmed.parse::<i64>() {
            if v > i32::MAX as i64 {
                return format!("{}L", trimmed);
            }
        }
    }
    trimmed.to_string()
}

/// Resolve the declared Java type of a variable expression.
/// Handles already-rendered camelCase Java expressions against snake_case keys.
/// Cascade: local_vars -> parameters -> package_vars -> out_local_vars.
pub(crate) fn resolve_var_java_type(expr: &str, proc: &ProcedureInfo) -> Option<String> {
    let name = expr.trim();
    let base = name.split(['.', '(']).next().unwrap_or(name);
    if base.is_empty() {
        return None;
    }
    if let Some(ty) = proc.local_vars.get(&base.to_lowercase()) {
        return Some(ty.clone());
    }
    let base_key = base.to_lowercase().replace('_', "");
    for (var_name, var_type) in &proc.local_vars {
        if var_name.to_lowercase().replace('_', "") == base_key {
            return Some(var_type.clone());
        }
    }
    for p in &proc.parameters {
        if p.name.to_lowercase().replace('_', "") == base_key || crate::naming::snake_to_camel(&p.name) == base {
            return Some(p.java_type.clone());
        }
    }
    for (var_name, info) in &proc.package_vars {
        if var_name.to_lowercase().replace('_', "") == base_key {
            return Some(info.java_type.clone());
        }
    }
    for (var_name, ty) in &proc.out_local_vars {
        if var_name.to_lowercase().replace('_', "") == base_key {
            return Some(ty.clone());
        }
    }
    None
}

/// Issue #144 batch4c (Python `_inner_type_is_string` 对偶): carrier/声明
/// 内层类型是否 String-ish。裸子串 "String" 会误中 `Map<String, Object>`。
pub(crate) fn inner_type_is_string(inner_type: &str) -> bool {
    let t = inner_type.trim();
    t.contains("String") && !t.contains('<')
}

/// Issue #144 batch4c (Python `_todo_stub_typed` 对偶): 未解析函数 stub
/// （`/* TOBEFIX/TODO: implement … */ null`）按目标内层类型换类型保真空值，
/// 保留注释本体 —— 裸 null 在 `AtomicReference<>` 菱形推断下无法定型。
pub(crate) fn todo_stub_typed(expr: &str, inner_type: &str) -> String {
    let t = inner_type.trim();
    if t.is_empty() {
        return expr.to_string();
    }
    // Issue #153: the unresolved-fn stub is a generic <T> call — it already
    // infers the AtomicReference inner type and must throw at runtime, so it
    // is passed through untouched (appending a typed empty would be a syntax
    // error and would also swallow the failure).
    if expr.contains("fluxgaussUnresolvedFn(") {
        return expr.to_string();
    }
    if inner_type_is_string(t) {
        let e = expr.trim_start();
        return if e.starts_with("String.valueOf(") { expr.to_string() } else { format!("String.valueOf({})", expr) };
    }
    let stub = if t.starts_with("Map<") || t.starts_with("java.util.Map") {
        "new java.util.HashMap<>()".to_string()
    } else if t.starts_with("List<") || t.starts_with("java.util.List") || t.starts_with("java.util.ArrayList") {
        "new java.util.ArrayList<>()".to_string()
    } else if t.starts_with("Set<") || t.starts_with("java.util.Set") {
        "new java.util.HashSet<>()".to_string()
    } else if t == "Object" || matches!(t, "long" | "int" | "double" | "float" | "boolean" | "char" | "byte" | "short")
    {
        return expr.to_string();
    } else {
        format!("({}) null", t)
    };
    let trimmed = expr.trim_end();
    if trimmed.ends_with("null") {
        if let Some(idx) = trimmed.rfind("null") {
            return format!("{}{}", &trimmed[..idx], stub);
        }
    }
    format!("{} {}", expr, stub)
}

/// True when the expression is a single unqualified variable reference, i.e. the
/// only shape for which `resolve_var_java_type` describes the EXPRESSION rather
/// than merely its receiver.
fn looks_like_string_expr(expr: &str) -> bool {
    let t = expr.trim();
    if t.starts_with('"') || t.starts_with("String.valueOf(") {
        return true;
    }
    // Issue #144 batch5f (Python `_looks_string_java` 对偶): String.format/
    // join/copyValueOf、.replace(/.concat(/_substr(/.toString()/.getMessage(
    // 均产出 String；已含数值安全形态的表达式不再视作 String 拼接。
    if t.contains("instanceof Number")
        || t.contains(".longValue()")
        || t.contains(".intValue()")
        || t.contains("_toLong(")
        || t.contains("_toInteger(")
        || t.contains("_toDouble(")
    {
        return false;
    }
    regex::Regex::new(
        r#"String\.(format|valueOf|join|copyValueOf)\(|\.replace\(|\.concat\(|_substr\(|\.toString\(\)|\.getMessage\("#,
    )
    .unwrap()
    .is_match(t)
}

fn looks_like_timestamp_expr(expr: &str, proc: &ProcedureInfo) -> bool {
    let t = expr.trim();
    if t.starts_with("new java.sql.Timestamp") || t.starts_with("java.sql.Timestamp") {
        return true;
    }
    is_bare_identifier(t) && resolve_var_java_type(t, proc).as_deref().map(|s| s.contains("Timestamp")).unwrap_or(false)
}

fn looks_like_numeric_expr(expr: &str) -> bool {
    let t = expr.trim();
    t.ends_with("L")
        || t.ends_with("l")
        || t.contains(".longValue()")
        || t.contains(".intValue()")
        || t.contains(".doubleValue()")
        || t.contains("Long.parseLong")
        || t.contains("Integer.parseInt")
}

fn is_bare_identifier(expr: &str) -> bool {
    let t = expr.trim();
    !t.is_empty()
        && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        && !t.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(true)
}

/// True when `inner` is a bare identifier naming an IN parameter that the
/// service emitter declares as a Java primitive (`long`, `int`, ...). Only
/// parameters are emitted via `boxed_to_primitive`; locals stay boxed, so a
/// `Long` local legitimately supports `== null`.
fn is_primitive_emitted_param(inner: &str, proc: &ProcedureInfo) -> bool {
    let base = inner.trim().trim_start_matches('(').trim_end_matches(')').split(['.', '(']).next().unwrap_or("");
    if base.is_empty() || !is_bare_identifier(base) {
        return false;
    }
    proc.parameters.iter().any(|p| {
        if p.is_out() {
            return false;
        }
        let java_name = crate::naming::snake_to_camel(&p.name);
        if java_name != base && !p.name.eq_ignore_ascii_case(base) {
            return false;
        }
        // Share the service emitter's signature decision: `default null` and
        // `IS [NOT] NULL` sentinel params stay boxed, so `== null` is legal.
        matches!(
            crate::generate::service::in_param_signature_type(p, proc),
            "long" | "int" | "boolean" | "double" | "float" | "short" | "byte"
        )
    })
}

/// Whether a rendered value contains the Long literal `0L` as a standalone
/// token (not as a digit suffix: 100L/1000L contain "0L" as a substring but
/// are not the zero literal). Used to decide integer narrowing.
fn is_long_literal(expr: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?:\D|^)0[lL](?:\D|$)").unwrap());
    RE.is_match(expr)
}

fn has_decimal_literal(expr: &str) -> bool {
    let bytes = expr.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() && (i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_')) {
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// True if the rendered expression yields a Java `double`.
fn produces_double(expr: &str) -> bool {
    expr.contains("Double.parseDouble")
        || expr.contains(".doubleValue()")
        || expr.contains("Math.pow")
        || expr.contains("Math.sqrt")
        || expr.contains(" / ")
        || has_decimal_literal(expr)
}

/// Depth-0-aware variant of `produces_double`: markers nested inside call
/// arguments (`BigDecimal.valueOf(a / b)`, `String.valueOf(x.doubleValue())`)
/// do not make the OUTER expression a double — a `v.multiply(..).divide(..)`
/// chain stays BigDecimal even when an argument contains ` / `.
fn produces_double_top(expr: &str) -> bool {
    let t = strip_outer_parens_all(expr.trim());
    let b = t.as_bytes();
    // Pass 1: a `/` or `.`+digit at bracket depth 0 is a top-level numeric
    // division / decimal literal — the expression yields double.
    let mut depth = 0i32;
    let mut i = 0usize;
    let mut prev_digit = false;
    while i < b.len() {
        let c = b[i];
        match c {
            b'"' | b'\'' => {
                let q = c;
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                    } else if b[i] == q {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                prev_digit = false;
                continue;
            }
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b'/' if depth == 0
                && (i == 0 || (b[i - 1] != b'/' && b[i - 1] != b'*'))
                && (i + 1 >= b.len() || (b[i + 1] != b'/' && b[i + 1] != b'*')) =>
            {
                return true;
            }
            b'.' if depth == 0 && prev_digit && i + 1 < b.len() && b[i + 1].is_ascii_digit() => return true,
            _ => {}
        }
        prev_digit = c.is_ascii_digit();
        i += 1;
    }
    // Pass 2: double-yielding call markers that start at bracket depth 0.
    // Any depth-0 `Math.*` call is treated as double-producing: the consumers
    // only use this to pick `(long)` narrowing, which is a harmless identity
    // cast on the long/int-returning Math fns (round/floorDiv/*Exact) and
    // avoids the inconvertible `(Number)(primitive)` fallback.
    const MARKERS: [&str; 4] = [".doubleValue()", "Math.pow", "Math.sqrt", "Double.parseDouble"];
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                let q = b[i];
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                    } else if b[i] == q {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            _ => {
                if depth == 0 && (MARKERS.iter().any(|m| t[i..].starts_with(m)) || t[i..].starts_with("Math.")) {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// True if the expression yields a PRIMITIVE int. Java will not convert `int` to
/// a boxed `Long`, so such an expression must never be passed through unboxed to
/// a Long target — it has to be routed via `((Number) expr).longValue()`.
fn produces_primitive_int(expr: &str) -> bool {
    expr.contains(".length()")
        || expr.contains(".size()")
        || expr.contains(".indexOf(")
        || expr.contains(".lastIndexOf(")
        || expr.contains(".compareTo(")
        || expr.contains(".hashCode()")
        || expr.contains(".charAt(")
        || expr.contains(".ordinal()")
        || expr.contains(".intValue()")
        || expr.contains("(int)")
}

pub(crate) fn coerce_for_type(expr: &str, target_type: Option<&str>, proc: &ProcedureInfo) -> String {
    let trimmed = expr.trim();
    if let Some(t) = target_type {
        if t == "String"
            && (trimmed.starts_with("Double.parseDouble")
                || trimmed.starts_with("Long.parseLong")
                || trimmed.starts_with("Integer.parseInt")
                || trimmed.starts_with("Math."))
        {
            return format!("String.valueOf({})", trimmed);
        }
        if t.contains("Timestamp") {
            if let Some(s) = simplify_ts_expr(trimmed) {
                return s;
            }
        }
        if (t.contains("java.sql.Date") || t == "Date") && trimmed.starts_with("new java.sql.Timestamp") {
            return format!("new java.sql.Date(({}).getTime())", trimmed);
        }
        if (t.contains("java.sql.Date") || t == "Date")
            && (trimmed.contains("java.time.LocalDate") || trimmed.contains(".toLocalDate()"))
            && !trimmed.starts_with("java.sql.Date.valueOf(")
        {
            return format!("java.sql.Date.valueOf({})", trimmed);
        }
    }
    // Early-exit: if target is BigDecimal and expr is already a BigDecimal value,
    // don't double-wrap with BigDecimal.valueOf()
    if let Some(t) = target_type {
        if t.contains("BigDecimal") && is_bigdecimal_var(trimmed, proc) {
            return trimmed.to_string();
        }
    }
    // Issue #192: null-propagating ternaries `((g) ? null : (x))` yield a
    // boxed-or-null result — coercing the whole ternary (`valueOf`,
    // `Number.longValue()`, casts) either fails to compile or NPEs on the
    // NULL branch. Recurse on the value branch only; primitive targets
    // get their zero literal in place of `null`.
    if let Some(tt) = target_type {
        let t = strip_outer_parens_all(trimmed);
        if has_top_level_question(t) {
            if let Some((cond, then, els)) = split_top_level_ternary(t) {
                let (null_is_then, val) = if then == "null" {
                    (true, els)
                } else if els == "null" {
                    (false, then)
                } else {
                    (false, "")
                };
                if !val.is_empty() {
                    let null_lit = match tt {
                        "long" => "0L",
                        "int" | "short" | "byte" => "0",
                        "double" => "0.0",
                        "float" => "0.0f",
                        "boolean" => "false",
                        "char" => "'\\u0000'",
                        _ => "null",
                    };
                    let coerced = coerce_for_type(val, Some(tt), proc);
                    return if null_is_then {
                        format!("({} ? {} : ({}))", cond, null_lit, coerced)
                    } else {
                        format!("({} ? ({}) : {})", cond, coerced, null_lit)
                    };
                }
            }
        }
    }
    if is_nullish_java_expr(trimmed) {
        let mut default: Option<String> = None;
        if let Some(t) = target_type {
            if t.contains("BigDecimal") {
                default = Some("java.math.BigDecimal.ZERO".to_string());
            } else if t == "Double" || t == "double" {
                default = Some("0.0d".to_string());
            } else if t == "Float" || t == "float" {
                default = Some("0.0f".to_string());
            } else if t == "Integer" || t == "int" {
                default = Some("0".to_string());
            } else if t == "Long" || t == "long" {
                default = Some("0L".to_string());
            } else if t == "Boolean" || t == "boolean" {
                default = Some("false".to_string());
            } else if t == "String" {
                default = Some("null".to_string());
            }
        }
        // 未解析 stub（`/* TOBEFIX/TODO */ null`）按目标类型给保真空值
        // （Python `_todo_stub_typed` 对偶）：Object→null、Map→HashMap、
        // List→ArrayList、Set→HashSet——裸 `0` 会让 `(Map)(Object) oTable`
        // 这类下游强转在运行时 CCE（fncSplitClob 族）。
        let default = default.unwrap_or_else(|| {
            if trimmed == "null" {
                return "null".to_string();
            }
            if trimmed.contains("/*") {
                if let Some(t) = target_type {
                    if t.starts_with("Map<") || t.starts_with("java.util.Map") {
                        return "new java.util.HashMap<>()".to_string();
                    }
                    if t.starts_with("List<") || t.starts_with("java.util.List") || t.starts_with("java.util.ArrayList")
                    {
                        return "new java.util.ArrayList<>()".to_string();
                    }
                    if t.starts_with("Set<") || t.starts_with("java.util.Set") {
                        return "new java.util.HashSet<>()".to_string();
                    }
                }
                return "null".to_string();
            }
            "0".to_string()
        });
        // TOBEFIX marker must survive coercion to a type default, otherwise the
        // unresolved-name warning silently disappears from generated code (Task 6).
        if trimmed.contains("/* TOBEFIX") {
            if let Some(end) = trimmed.find("*/") {
                // find() returns the index of `*`; `*/` is 2 bytes wide, so the
                // slice must extend past the trailing `/` (…[..=end] would drop it).
                return format!("{} {}", &trimmed[..end + 2], default);
            }
        }
        return default;
    }
    if trimmed == "\"\"" || trimmed == "''" {
        if let Some(t) = target_type {
            if t.contains("Timestamp") {
                return "new java.sql.Timestamp(0)".to_string();
            }
            if t.contains("java.sql.Date") || t == "Date" {
                return "new java.sql.Date(0)".to_string();
            }
            // Issue #57: empty string '' → NUMBER is implicitly NULL in GaussDB
            if t == "Long"
                || t == "long"
                || t == "Integer"
                || t == "int"
                || t == "Double"
                || t == "double"
                || t == "Float"
                || t == "float"
                || t.contains("BigDecimal")
                || t.contains("BigInteger")
            {
                return "null".to_string();
            }
        }
        return trimmed.to_string();
    }
    // String literal → numeric. `"1"` / `"3.1"` must parse; `(Number)("1")` does not compile.
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        match target_type {
            Some(t) if t == "Long" || t == "long" => {
                if inner.is_empty() {
                    return "0L".to_string();
                }
                if inner.parse::<i64>().is_ok() {
                    return format!("{}L", inner);
                }
                return format!("((Number)(Double.parseDouble({}))).longValue()", trimmed);
            }
            Some(t) if t == "Integer" || t == "int" => {
                if inner.is_empty() {
                    return "0".to_string();
                }
                if inner.parse::<i32>().is_ok() {
                    return inner.to_string();
                }
                return format!("((Number)(Double.parseDouble({}))).intValue()", trimmed);
            }
            Some(t) if t == "Double" || t == "double" => {
                if inner.is_empty() {
                    return "0.0d".to_string();
                }
                return format!("Double.parseDouble({})", trimmed);
            }
            Some(t) if t.contains("BigDecimal") => {
                if inner.is_empty() {
                    return "java.math.BigDecimal.ZERO".to_string();
                }
                return format!("new java.math.BigDecimal({})", trimmed);
            }
            _ => {}
        }
    }
    // Issue #72: never emit `(Number) <String>`. When the source resolves to a
    // String and the target is numeric, parse instead of cast.
    //
    // Only a BARE identifier qualifies. resolve_var_java_type() base-splits on
    // '.'/'(' and so reports the RECEIVER's type: for `strVar.length()` it says
    // "String" even though the expression is an int. Wrapping that would emit
    // Long.parseLong(int), which does not compile. String.valueOf() is used
    // defensively so any future mis-resolution degrades to a runtime concern
    // rather than a compile break.
    if is_bare_identifier(trimmed) && resolve_var_java_type(trimmed, proc).as_deref() == Some("String") {
        match target_type {
            Some(t) if t == "Long" || t == "long" => {
                return format!("_toLong({})", trimmed);
            }
            Some(t) if t == "Integer" || t == "int" => {
                return format!("Integer.parseInt(String.valueOf({}))", trimmed);
            }
            Some(t) if t == "Double" || t == "double" => {
                return format!("Double.parseDouble(String.valueOf({}))", trimmed);
            }
            Some(t) if t.contains("BigDecimal") => {
                return format!("new java.math.BigDecimal(String.valueOf({}))", trimmed);
            }
            _ => {}
        }
    }
    // Issue #136-D: same String→numeric parse when the source is a CALL whose
    // return type resolves to String (`this.fncText(...)`, `svc.fncText(...)`).
    // `(Number)` cannot cast a String — route through String.valueOf like #72.
    if call_expr_return_type(trimmed, proc).as_deref() == Some("String") {
        match target_type {
            Some(t) if t == "Long" || t == "long" => {
                return format!("_toLong({})", trimmed);
            }
            Some(t) if t == "Integer" || t == "int" => {
                return format!("Integer.parseInt(String.valueOf({}))", trimmed);
            }
            Some(t) if t == "Double" || t == "double" => {
                return format!("Double.parseDouble(String.valueOf({}))", trimmed);
            }
            Some(t) if t.contains("BigDecimal") => {
                return format!("new java.math.BigDecimal(String.valueOf({}))", trimmed);
            }
            _ => {}
        }
    }
    // String-producing expression chains (`String.valueOf(..).concat(..)`,
    // `.substring(..)`, `.replace(..)`) assigned to a numeric local — same
    // parse convention as the bare-identifier and call arms above.
    if looks_string_expr(trimmed, proc)
        && !trimmed.contains("parseLong")
        && !trimmed.contains("parseInt")
        && !trimmed.contains("parseDouble")
    {
        match target_type {
            Some(t) if t == "Long" || t == "long" => {
                return format!("_toLong({})", trimmed);
            }
            Some(t) if t == "Integer" || t == "int" => {
                return format!("Integer.parseInt(String.valueOf({}))", trimmed);
            }
            Some(t) if t == "Double" || t == "double" => {
                return format!("Double.parseDouble(String.valueOf({}))", trimmed);
            }
            Some(t) if t.contains("BigDecimal") => {
                return format!("new java.math.BigDecimal(String.valueOf({}))", trimmed);
            }
            _ => {}
        }
    }
    match target_type {
        Some(t) if t.contains("BigDecimal") && trimmed.starts_with('"') => {
            format!("new java.math.BigDecimal({})", trimmed)
        }
        Some(t)
            if t.contains("BigDecimal")
                && !trimmed.starts_with("java.math.BigDecimal")
                && !trimmed.starts_with("new java.math.BigDecimal")
                && !trimmed.starts_with("((java.math.BigDecimal)")
                && !outermost_is_bigdecimal_call(trimmed)
                && (trimmed.starts_with("Math.")
                    || (trimmed.contains("Math.")
                        && trimmed
                            .chars()
                            .next()
                            .map(|c| c.is_ascii_digit() || c == '(' || c == '-')
                            .unwrap_or(false))) =>
        {
            format!("java.math.BigDecimal.valueOf({})", java_int_lit(trimmed))
        }
        Some(t) if t.contains("BigDecimal") && trimmed.chars().all(|c| c.is_ascii_digit()) => {
            format!("java.math.BigDecimal.valueOf({})", java_int_lit(trimmed))
        }
        Some(t)
            if t.contains("BigDecimal")
                && trimmed.starts_with("java.util.Optional")
                && trimmed.ends_with(".orElse(null)") =>
        {
            // Optional<Integer>-or-null → BigDecimal-or-null; preserves SQL
            // NULL instead of NPE-ing on ((Number) optional).longValue().
            optional_unwrap(trimmed, "__n -> java.math.BigDecimal.valueOf(__n.longValue())", "null")
                .unwrap_or_else(|| trimmed.to_string())
        }
        Some(t)
            if t.contains("BigDecimal")
                && dot_get_at_top_level(trimmed)
                && !trimmed.starts_with("new java.math.BigDecimal") =>
        {
            // If arithmetic operators are present beyond .get(), the result is already a primitive
            let has_arithmetic = trimmed.contains(" * ")
                || trimmed.contains(" + ")
                || trimmed.contains(" - ")
                || trimmed.contains(" / ");
            if has_arithmetic {
                format!("java.math.BigDecimal.valueOf({})", java_int_lit(trimmed))
            } else {
                format!("java.math.BigDecimal.valueOf(((Number) {}).longValue())", trimmed)
            }
        }
        Some(t) if t.contains("BigDecimal") && trimmed.contains("this.") && !trimmed.starts_with('(') => {
            // Issue #136-A: a blind `(BigDecimal)` cast only compiles when the
            // callee actually returns BigDecimal — `RETURN NUMBER` functions
            // emit `Long`. Resolve the sibling return type and convert
            // numerics via valueOf instead.
            match call_expr_return_type(trimmed, proc).as_deref() {
                Some(rt)
                    if !rt.contains("BigDecimal")
                        && (rt.contains("Long")
                            || rt.contains("long")
                            || rt.contains("Integer")
                            || rt.contains("int")
                            || rt.contains("Double")
                            || rt.contains("double")
                            || rt.contains("Float")
                            || rt.contains("float")
                            || rt.contains("Short")
                            || rt.contains("short")
                            || rt.contains("Byte")
                            || rt.contains("byte")) =>
                {
                    format!("java.math.BigDecimal.valueOf({})", trimmed)
                }
                _ => format!("((java.math.BigDecimal) {})", trimmed),
            }
        }
        Some(t)
            if t.contains("BigDecimal")
                && trimmed.contains('.')
                && !trimmed.starts_with('"')
                && !is_nullish_java_expr(trimmed)
                && !trimmed.contains("this.")
                && !trimmed.contains(".multiply(")
                && !trimmed.contains(".add(")
                && !trimmed.contains(".subtract(")
                && !trimmed.contains(".divide(")
                && !trimmed.contains(".setScale(")
                && !trimmed.contains(".abs(")
                && !trimmed.contains(".negate(")
                && !trimmed.contains(".remainder(")
                && !trimmed.contains(".pow(")
                && !trimmed.contains(".max(")
                && !trimmed.contains(".min(")
                && !trimmed.contains(".stripTrailingZeros(")
                && !outermost_is_bigdecimal_call(trimmed)
                && !trimmed.contains("BigDecimal.valueOf(")
                && !trimmed.contains("BigDecimal.ZERO")
                && !trimmed.contains("BigDecimal.ONE")
                && !trimmed.starts_with("new java.math.BigDecimal") =>
        {
            format!("java.math.BigDecimal.valueOf({})", java_int_lit(trimmed))
        }
        Some(t)
            if t.contains("BigDecimal")
                && !trimmed.contains("BigDecimal")
                && !trimmed.contains("String.valueOf(")
                && !trimmed.starts_with('"')
                && !trimmed.contains("this.")
                && !trimmed.contains(".multiply(")
                && !trimmed.contains(".add(")
                && !trimmed.contains(".subtract(")
                && !trimmed.contains(".divide(")
                && !trimmed.contains(".setScale(")
                && !trimmed.contains(".abs(")
                && !trimmed.contains(".negate(")
                && !trimmed.contains(".remainder(")
                && !trimmed.contains(".pow(")
                && !trimmed.contains(".max(")
                && !trimmed.contains(".min(")
                && !trimmed.contains(".stripTrailingZeros(")
                && !outermost_is_bigdecimal_call(trimmed) =>
        {
            format!("java.math.BigDecimal.valueOf({})", java_int_lit(trimmed))
        }
        // java.util.Optional producers (ARRAY_POSITION/ARRAY_LENGTH) already
        // yield boxed Integer-or-null — ((Number)..).intValue() would NPE.
        Some(t)
            if (t == "Integer" || t == "int")
                && trimmed.contains(".get(")
                && !trimmed.starts_with("java.util.Optional") =>
        {
            format!("((Number) {}).intValue()", trimmed)
        }
        Some(t)
            if (t == "Long" || t == "long")
                && trimmed.contains(".get(")
                && !trimmed.contains(" * ")
                && !trimmed.contains(" + ")
                && !trimmed.contains(" - ")
                && !trimmed.contains(" / ") =>
        {
            format!("((Number) {}).longValue()", trimmed)
        }
        Some(t) if t == "java.sql.Timestamp" && trimmed.contains(".get(") => {
            format!("((java.sql.Timestamp) {})", trimmed)
        }
        Some(t) if t == "java.sql.Date" && trimmed.contains(".get(") => {
            format!("((java.sql.Date) {})", trimmed)
        }
        Some(t) if t == "Long" && trimmed.chars().all(|c| c.is_ascii_digit()) => {
            format!("Long.valueOf({})", java_int_lit(trimmed))
        }
        Some(t)
            if t == "String"
                && trimmed != "null"
                && !trimmed.starts_with("String.valueOf(")
                && !trimmed.contains(".concat(String")
                && !trimmed.contains(".substring(")
                && !trimmed.contains(".toUpperCase()")
                && !trimmed.contains(".toLowerCase()")
                && !trimmed.contains(".trim()")
                && !trimmed.contains(".replace(")
                && !(trimmed.starts_with('"')
                    && !trimmed.contains(".length()")
                    && !trimmed.contains(".indexOf(")
                    && !trimmed.contains(".charAt(")
                    && !trimmed.contains(" + ")
                    && !trimmed.contains(" - ")) =>
        {
            format!("String.valueOf({})", trimmed)
        }
        Some(t) if t.starts_with("Map<") && trimmed.contains("this.") && !trimmed.starts_with('(') => {
            format!("(Map<String, Object>) {}", trimmed)
        }
        Some(t) if (t == "Long" || t == "long") && trimmed.contains(".indexOf(") && !trimmed.contains("(long)") => {
            format!("(long)({})", trimmed)
        }
        Some(t) if (t == "Long" || t == "long") && produces_double_top(trimmed) => {
            // `Math.round(...)/Math.pow(...)` and friends yield a primitive
            // double even when the expression text mentions BigDecimal —
            // `.longValue()` cannot dereference a primitive. Narrow with a
            // `(long)` cast; it autoboxes for boxed-Long targets.
            format!("(long)({})", trimmed)
        }
        Some(t) if (t == "Long" || t == "long") && trimmed.contains("BigDecimal") => {
            format!("({}).longValue()", trimmed)
        }
        // #verify16: RHS is a BigDecimal-TYPED variable whose NAME doesn't
        // mention "BigDecimal" (e.g. `v_last_price`) — the contains() rule
        // above misses it and the raw BigDecimal leaks into a Long slot.
        Some(t)
            if (t == "Long" || t == "long")
                && !trimmed.contains('(')
                && resolve_var_java_type(trimmed, proc).is_some_and(|s| s.contains("BigDecimal")) =>
        {
            format!("({}).longValue()", trimmed)
        }
        Some(t)
            if (t == "Long" || t == "long")
                && (trimmed.contains(" * ")
                    || trimmed.contains(" + ")
                    || trimmed.contains(" - ")
                    || trimmed.contains(" / "))
                && !trimmed.starts_with("java.util.Optional")
                && !trimmed.starts_with("new ")
                && !produces_double(trimmed)
                && !produces_primitive_int(trimmed) =>
        {
            trimmed.to_string()
        }
        // Nullable boxed-Long producers must NOT be routed through
        // Number.longValue() — that unboxes null into an NPE where Oracle
        // semantics assign NULL. Keep the Long expression as-is. Covers
        // coll.NEXT/PRIOR/FIRST/LAST (`cond ? Long.valueOf(..) : null`) and
        // bounds-guarded element reads (`cond ? list.get(..) : null`); the
        // `List<?>` carve-out keeps the (Number) wrap that untyped captures
        // need to compile.
        Some(t)
            if t == "Long"
                && trimmed.contains(" : null)")
                && (trimmed.contains("Long.valueOf(")
                    || (trimmed.contains(".get(") && !trimmed.contains("List<?>"))) =>
        {
            trimmed.to_string()
        }
        Some(t)
            if (t == "Integer" || t == "int")
                && trimmed.starts_with("java.util.Optional")
                && trimmed.ends_with(".orElse(null)") =>
        {
            // Optional<Integer>-or-null → Integer-or-null / 0 for primitives.
            let default = if t == "int" { "0" } else { "null" };
            optional_unwrap(trimmed, "Number::intValue", default).unwrap_or_else(|| trimmed.to_string())
        }
        Some(t) if (t == "Long" || t == "long") => {
            // Optional<Integer>-or-null: `((Number) opt).longValue()` NPEs on
            // SQL NULL — unwrap to Long-or-null (boxed) / 0L (primitive).
            if trimmed.starts_with("java.util.Optional") && trimmed.ends_with(".orElse(null)") {
                let default = if t == "long" { "0L" } else { "null" };
                return optional_unwrap(trimmed, "Number::longValue", default).unwrap_or_else(|| trimmed.to_string());
            }
            if looks_like_timestamp_expr(trimmed, proc) {
                format!("{}.getTime()", trimmed)
            } else if looks_like_string_expr(trimmed) {
                // Issue #153 r6: String→Long coercion must preserve SQL NULL
                // (TO_NUMBER(NULL) → NULL), not NFE on "null"/null input.
                format!("_toLong({})", trimmed)
            } else if trimmed.ends_with(".length()")
                || trimmed.ends_with(".size()")
                || trimmed.contains(".indexOf(")
                || trimmed.contains(".intValue()")
                || matches!(
                    resolve_var_java_type(trimmed, proc).as_deref(),
                    Some("int") | Some("Integer") | Some("long") | Some("Long")
                )
            {
                // int-producing exprs cannot cast to Number — box directly.
                // Long→Long needs no wrap: Long.valueOf(Long) unboxes and
                // NPEs on SQL NULL.
                if t == "Long" && resolve_var_java_type(trimmed, proc).as_deref() == Some("Long") {
                    trimmed.to_string()
                } else {
                    format!("Long.valueOf({})", trimmed)
                }
            } else if trimmed.contains('?') && trimmed.contains('"') {
                // String-typed ternary (NVL/CASE mixing quoted literals and
                // String vars) cannot cast to Number — parse the text.
                format!("_toLong({})", trimmed)
            } else {
                format!("((Number)({})).longValue()", trimmed)
            }
        }
        Some(t) if t == "String" && looks_like_numeric_expr(trimmed) => {
            format!("String.valueOf({})", trimmed)
        }
        // Issue #136 batch-4 F4: Object-typed sources into a Map slot need an
        // explicit cast (record reads produce Object from .get()). `.get(` is
        // only safe when the container is Map-typed — `List<Long>.get()`
        // returns Long and a Long→Map cast does not compile.
        Some(t)
            if (t.starts_with("Map<") || t.contains("Map<String"))
                && !trimmed.contains("Map<")
                && !trimmed.starts_with("((")
                && {
                    let src = resolve_var_java_type(trimmed, proc).unwrap_or_default();
                    src == "Object"
                        || trimmed.contains("getOrDefault(")
                        || (trimmed.contains(".get(") && (src.contains("Map<") || src.contains("Map<String")))
                } =>
        {
            format!("((Map<String, Object>) {})", trimmed)
        }
        // Issue #144 batch5f (Python `_coerce_type` Object→List/Map 对偶):
        // Object 源（三元 lub、.get() 返回 Object）→ List 目标 —— 显式 cast
        // （unchecked 但可编译）。
        Some(t)
            if (t.contains("List<") || t.contains("java.util.List"))
                && !trimmed.contains("List<")
                && !trimmed.starts_with("((")
                && trimmed != "null"
                && (resolve_var_java_type(trimmed, proc).as_deref() == Some("Object")
                    || call_expr_return_type(trimmed, proc).as_deref() == Some("Object")) =>
        {
            format!("({}) {}", t, trimmed)
        }
        // Issue #136 batch-4 F4 / batch-5 R2: Map<->List assignments have no
        // sound Java coercion, but `null` silently dropped the value and a
        // bare assignment did not compile. Emit a compile-safe cast through
        // Object with the TOBEFIX marker kept visible — javac accepts the
        // unchecked cast, and a genuine type mismatch surfaces as a runtime
        // ClassCastException at the assignment site instead of vanishing.
        // TOBEFIX-degraded exprs (`/* TOBEFIX */ 0`) and bare int literals have
        // no sound coercion into a collection slot — emit a compile-safe null
        // cast through Object (same convention as the Map<->List arms below).
        // Call-shaped RHS into a List slot: service calls declared `Object`
        // (or unresolvable cross-service calls) do not convert to `List<T>`
        // implicitly — route through `(Object)` so any reference return type
        // compiles. Known-primitive returns are excluded (`(Object) int`
        // would not compile either, but that shape was already broken).
        Some(t)
            if t.contains("List<")
                && !trimmed.contains("List<")
                && !trimmed.contains("Map<")
                && !trimmed.contains("ArrayList")
                && !trimmed.starts_with("((")
                && trimmed.contains('(')
                && trimmed.ends_with(')')
                && !call_expr_return_type(trimmed, proc).is_some_and(|rt| {
                    matches!(
                        rt.as_str(),
                        "int"
                            | "Integer"
                            | "long"
                            | "Long"
                            | "short"
                            | "Short"
                            | "byte"
                            | "Byte"
                            | "double"
                            | "Double"
                            | "float"
                            | "Float"
                            | "boolean"
                            | "Boolean"
                    )
                }) =>
        {
            format!("(({}) (Object) {})", t, trimmed)
        }
        Some(t)
            if (t.contains("List<")
                || t.contains("java.util.List")
                || t.starts_with("Map<")
                || t.contains("Map<String"))
                && trimmed.chars().all(|c| c.is_ascii_digit()) =>
        {
            format!("/* TOBEFIX: literal->collection assignment has no sound coercion */ (({}) (Object) null)", t)
        }
        // Issue #153: TOBEFIX-degraded RHS (incl. the unresolved-fn throwing
        // stub) keeps its expression inside the cast — substituting `null`
        // would silently drop the runtime failure the stub exists to raise.
        Some(t)
            if (t.contains("List<")
                || t.contains("java.util.List")
                || t.starts_with("Map<")
                || t.contains("Map<String"))
                && trimmed.contains("TOBEFIX") =>
        {
            format!(
                "/* TOBEFIX: literal->collection assignment has no sound coercion */ (({}) (Object) {})",
                t, trimmed
            )
        }
        Some(t)
            if (t.contains("List<") || t.contains("java.util.List"))
                && (resolve_var_java_type(trimmed, proc).is_some_and(|s| s.contains("Map<"))
                    || call_expr_return_type(trimmed, proc).is_some_and(|s| s.contains("Map<"))) =>
        {
            format!("/* TOBEFIX: Map->List assignment has no sound coercion */ (({}) (Object) {})", t, trimmed)
        }
        Some(t)
            if (t.starts_with("Map<") || t.contains("Map<String"))
                && (resolve_var_java_type(trimmed, proc).is_some_and(|s| s.contains("List<"))
                    || call_expr_return_type(trimmed, proc).is_some_and(|s| s.contains("List<"))) =>
        {
            format!("/* TOBEFIX: List->Map assignment has no sound coercion */ (({}) (Object) {})", t, trimmed)
        }
        _ => expr.to_string(),
    }
}

/// Issue #144 batch5g (Python `_java_primitive_kind` 对偶): 文本级原始值类型
/// 探测 —— xxxValue() 解包、显式原始值强转、原始值后缀字面量。不做类型推断，
/// 保守返回 None。
fn java_primitive_kind(expr: &str) -> Option<&'static str> {
    let s = expr.trim();
    for (suf, kind) in [
        (".longValue()", "long"),
        (".intValue()", "int"),
        (".doubleValue()", "double"),
        (".floatValue()", "float"),
        (".booleanValue()", "boolean"),
        (".shortValue()", "int"),
    ] {
        if s.ends_with(suf) {
            return Some(kind);
        }
    }
    if let Some(rest) = s.strip_prefix('(') {
        for k in ["long", "int", "double", "float", "boolean", "short", "byte", "char"] {
            if let Some(after) = rest.strip_prefix(k) {
                if after.starts_with(')') || after.starts_with(' ') {
                    return Some(match k {
                        "short" | "byte" | "char" => "int",
                        "long" => "long",
                        "int" => "int",
                        "double" => "double",
                        "float" => "float",
                        "boolean" => "boolean",
                        _ => return None,
                    });
                }
            }
        }
    }
    if regex::Regex::new(r"^-?\d+[lL]?$").unwrap().is_match(s) {
        return Some(if s.ends_with(['l', 'L']) { "long" } else { "int" });
    }
    if regex::Regex::new(r"^-?\d+\.\d+[dDfF]?$").unwrap().is_match(s) {
        return Some("double");
    }
    if s == "true" || s == "false" {
        return Some("boolean");
    }
    None
}

pub(crate) fn coerce_arg_to_type(arg: &str, target_type: &str, proc: &ProcedureInfo) -> String {
    let trimmed = arg.trim();
    let target_is_bigdecimal = target_type.contains("BigDecimal");
    let target_is_long = target_type == "long" || target_type == "Long";

    // Issue #136-B: refcursor OUT params were removed from the signature
    // (promoted to a List return) — passing one as an argument degrades to
    // `null` rather than `.get()` on a non-existent variable.
    if proc.parameters.iter().any(|p| {
        p.is_out()
            && p.is_refcursor()
            && p.name.to_lowercase().replace('_', "") == trimmed.to_lowercase().replace('_', "")
    }) {
        return "null".to_string();
    }

    // Unwrap AtomicReference OUT params when passed as regular-type args.
    // #verify16: when the TARGET param is itself AtomicReference<X>, the caller
    // must pass the CARRIER through untouched (both sides are OUT slots) —
    // unwrapping it to `.get()` yields a String into an AtomicReference slot.
    if target_type.starts_with("AtomicReference<")
        && (is_out_param(trimmed, proc)
            || proc
                .out_local_vars
                .iter()
                .any(|(k, _)| k.to_lowercase().replace("_", "") == trimmed.to_lowercase().replace("_", "")))
    {
        return trimmed.to_string();
    }
    if is_out_param(trimmed, proc)
        || proc
            .out_local_vars
            .iter()
            .any(|(k, _)| k.to_lowercase().replace("_", "") == trimmed.to_lowercase().replace("_", ""))
    {
        // OUT param / promoted local — pass .get() value, then coerce further
        return coerce_arg_to_type(&format!("{}.get()", trimmed), target_type, proc);
    }

    // #verify16: plain value passed to an AtomicReference<X> arg — wrap a
    // temporary carrier so the call compiles (write-back to the caller's
    // variable is intentionally dropped; flagged for review).
    if target_type.starts_with("AtomicReference<") && !trimmed.contains("AtomicReference") {
        let inner = target_type.trim_start_matches("AtomicReference<").trim_end_matches('>').trim().to_string();
        let wrapped = if inner == "String" && !trimmed.starts_with('"') && trimmed != "null" {
            format!("String.valueOf({})", trimmed)
        } else if inner.contains("Long") && produces_double_top(trimmed) {
            format!("(long)({})", trimmed)
        } else if inner.contains("Long") && trimmed.contains("BigDecimal") {
            format!("({}).longValue()", trimmed)
        } else {
            trimmed.to_string()
        };
        // Issue #144 batch4c (Python `_plan_out_arg` fallback 对偶): 显式类型
        // 参数 `new AtomicReference<T>(…)` 替代菱形推断；TODO-stub 结尾 null
        // 按内层类型保真（`_todo_stub_typed`）。
        let wrapped = if (wrapped.contains("TOBEFIX") || wrapped.contains("TODO: implement")) && !inner.is_empty() {
            todo_stub_typed(&wrapped, &inner)
        } else {
            wrapped
        };
        return format!("new java.util.concurrent.atomic.AtomicReference<{}>({})", inner, wrapped);
    }

    // Optional<Integer>-or-null producers (array_position/array_length):
    // unwrap per target type — casting the Optional to Number or parsing
    // "Optional[...]"/"null" as a number is a compile error or runtime bug.
    if trimmed.starts_with("java.util.Optional") && trimmed.ends_with(".orElse(null)") {
        if target_is_bigdecimal {
            return optional_unwrap(trimmed, "__n -> java.math.BigDecimal.valueOf(__n.longValue())", "null")
                .unwrap_or_else(|| trimmed.to_string());
        }
        if target_is_long {
            let default = if target_type == "long" { "0L" } else { "null" };
            return optional_unwrap(trimmed, "Number::longValue", default).unwrap_or_else(|| trimmed.to_string());
        }
        if target_type == "int" || target_type == "Integer" {
            let default = if target_type == "int" { "0" } else { "null" };
            return optional_unwrap(trimmed, "Number::intValue", default).unwrap_or_else(|| trimmed.to_string());
        }
    }

    if target_is_bigdecimal {
        if trimmed.chars().all(|c| c.is_ascii_digit()) {
            return format!("java.math.BigDecimal.valueOf({})", java_int_lit(trimmed));
        }
        if trimmed.chars().all(|c| c.is_ascii_digit() || c == '.') && trimmed.contains('.') {
            return format!("new java.math.BigDecimal(\"{}\")", trimmed);
        }
        if is_integer_type(trimmed, proc) {
            return format!("java.math.BigDecimal.valueOf({})", java_int_lit(trimmed));
        }
        // long-producing call/expr forms (`Long.parseLong`, `.longValue()`,
        // `.intValue()`, `Long.valueOf`) feed `valueOf(long)` directly —
        // a bare `long`/`Long` cannot convert to BigDecimal.
        if trimmed.contains("parseLong")
            || trimmed.contains("Long.valueOf(")
            || trimmed.contains(".longValue()")
            || trimmed.contains(".intValue()")
        {
            return format!("java.math.BigDecimal.valueOf({})", trimmed);
        }
        if dot_get_at_top_level(trimmed) {
            return format!("java.math.BigDecimal.valueOf(((Number) {}).longValue())", trimmed);
        }
    }

    // Issue #144 batch5g (Python `_java_primitive_kind`/`_boxed_for` 对偶):
    // 原始值 → 装箱类型无隐式转换，需 Xxx.valueOf(...)。
    if let Some(kind) = java_primitive_kind(trimmed) {
        let boxed = match kind {
            "long" => "Long",
            "int" => "Integer",
            "double" => "Double",
            "float" => "Float",
            "boolean" => "Boolean",
            _ => "",
        };
        if !boxed.is_empty() && target_type == boxed {
            return format!("{}.valueOf({})", target_type, trimmed);
        }
    }

    // Issue #144 batch5f/5g (Python `_coerce_java_arg` 对偶): String 表达式
    // 传给 Map 形参 —— Java 无 String→Map 转换，装进单键 Map 保持可编译、
    // 数据可流转。
    if target_type.contains("Map<String, Object>")
        && (trimmed.starts_with("String.valueOf(") || (trimmed.starts_with('"') && trimmed.ends_with('"')))
    {
        return format!(
            "new java.util.HashMap<String, Object>(java.util.Collections.singletonMap(\"_msg\", {}))",
            trimmed
        );
    }

    // Issue #144 batch5f/5g (Python `_coerce_java_arg` Map 形参对偶): Map 形参
    // 接收 .get()/Object 实参 —— 显式 cast；diamond 泛型实参补全为
    // <String, Object>（`new HashMap<>(...)` 推断为 HashMap<String,String>
    // 等具体参数化类型，与 Map<String,Object> 形参不兼容）。
    if target_type.contains("Map<")
        && trimmed != "null"
        && (trimmed.contains(".get(") || infer_arg_type_from_expr(trimmed, proc) == "Object")
    {
        let mut a = trimmed.to_string();
        if let Some(rest) = a.strip_prefix("new java.util.HashMap<>(") {
            a = format!("new java.util.HashMap<String, Object>({}", rest);
        } else if let Some(rest) = a.strip_prefix("new HashMap<>(") {
            a = format!("new java.util.HashMap<String, Object>({}", rest);
        }
        let already_map = a.starts_with("(Map")
            || a.starts_with("(java.util.Map")
            || a.starts_with("new java.util.HashMap")
            || a.starts_with("new HashMap");
        if already_map {
            return a;
        }
        return format!("({}) {}", target_type, a);
    }

    let target_is_int = target_type == "int" || target_type == "Integer";

    // java.util.Optional producers (ARRAY_POSITION/ARRAY_LENGTH) already
    // yield a boxed Integer-or-null — wrapping in ((Number)..).intValue()
    // would NPE on the SQL NULL case.
    if target_is_int && dot_get_at_top_level(trimmed) && !trimmed.starts_with("java.util.Optional") {
        return format!("((Number) {}).intValue()", trimmed);
    }

    if target_is_long {
        // `<ref>.get()` on an AtomicReference<Long> already yields Long-or-null —
        // `Long.parseLong(String.valueOf(..))` throws NFE on the null stub path
        // ("For input string: \"null\""), and `Long.valueOf` would unbox-NPE.
        // Pass the boxed value through; `.set()`/assignment accepts null.
        if target_type == "Long" && atomic_get_inner_type(trimmed, proc).as_deref() == Some("Long") {
            return trimmed.to_string();
        }
        let arg_type = infer_arg_type_from_expr(trimmed, proc);
        if arg_type == "BigDecimal" {
            return format!("({}).longValue()", trimmed);
        }
        if arg_type == "Object" {
            return format!("_toLong({})", trimmed);
        }
        if arg_type == "String" {
            return format!("_toLong({})", trimmed);
        }
        // int/long literals and primitive vars cannot widen+box to Long in one
        // step (`set(1)`, `fn(60)` fail javac) — box via Long.valueOf.
        if target_type == "Long" && arg_type == "long" {
            return format!("Long.valueOf({})", trimmed);
        }
    }

    // Issue #136-D: numeric args into a String parameter — a bare `1` does not
    // widen to String; `String.valueOf` preserves the implicit conversion.
    // `infer_arg_type_from_expr` reports bare digit literals as "long".
    // batch5f/5g: Map/List 源实参传 String 形参 —— String.valueOf 兜底
    // （BULK 收集变量误型）。
    if target_type == "String"
        && (trimmed.contains(".get(")
            || matches!(infer_arg_type_from_expr(trimmed, proc), "Object" | "long" | "BigDecimal" | "Map" | "List"))
    {
        return format!("String.valueOf({})", trimmed);
    }

    let target_is_date = target_type.contains("java.sql.Date") || target_type == "Date";
    let target_is_timestamp = target_type.contains("Timestamp");
    if (target_is_date || target_is_timestamp) && trimmed.contains(".get(") {
        let cast_type = if target_is_timestamp { "java.sql.Timestamp" } else { "java.sql.Date" };
        return format!("({}) ({})", cast_type, trimmed);
    }

    arg.to_string()
}

fn infer_arg_type_from_expr(expr: &str, proc: &ProcedureInfo) -> &'static str {
    let trimmed = expr.trim();
    // Issue #144 batch5 (Python `_lookup_var_type` parameters fallback 对偶):
    // SELECT INTO / mapper targets are often IN/OUT params, not locals —
    // without this fallback an Object→String/Long coercion decision is missed.
    let name_l = trimmed.to_lowercase();
    // Python `_lookup_var_type` 对偶：声明键保留 SQL 原始大小写，
    // 引用可能是另一种大小写 —— 逐一比较而非精确 get；形参查
    // name 与 snake_to_camel(name) 两种形态（Python 的 java_name）。
    let ty = proc
        .local_vars
        .iter()
        .find(|(vn, _)| vn.to_lowercase() == name_l || crate::naming::snake_to_camel(vn).eq_ignore_ascii_case(trimmed))
        .map(|(_, vt)| vt.as_str())
        .or_else(|| {
            proc.parameters
                .iter()
                .find(|p| {
                    p.name.eq_ignore_ascii_case(trimmed)
                        || crate::naming::snake_to_camel(&p.name).eq_ignore_ascii_case(trimmed)
                })
                .map(|p| p.java_type.as_str())
        });
    if let Some(ty) = ty {
        return match ty {
            "int" | "long" | "Integer" | "Long" => "long",
            "String" => "String",
            t if t.contains("BigDecimal") => "BigDecimal",
            t if t.starts_with("Map<") => "Map",
            t if t.starts_with("List<") => "List",
            _ => "Object",
        };
    }
    if trimmed.starts_with('"') {
        return "String";
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        return "long";
    }
    if trimmed.contains(".get(") {
        return "Object";
    }
    "Object"
}

/// `<recv>.get()` where `recv` names an `AtomicReference<T>` slot — OUT param,
/// promoted local (`out_local_vars`), or an `AtomicReference<T>`-typed local.
/// Returns the inner type `T` ("Long", "String", ...) or None.
fn atomic_get_inner_type(expr: &str, proc: &ProcedureInfo) -> Option<String> {
    let t = expr.trim();
    let recv = t.strip_suffix(".get()")?;
    if !is_bare_identifier(recv) {
        return None;
    }
    let norm = |s: &str| s.to_lowercase().replace('_', "");
    let recv_norm = norm(recv);
    // OUT param: java_type is the INNER type (AtomicReference<inner> in sig).
    for p in &proc.parameters {
        if p.is_out() && (norm(&p.name) == recv_norm || snake_to_camel(&p.name) == recv) {
            return Some(p.java_type.clone());
        }
    }
    // Promoted local: out_local_vars value IS the AtomicReference<inner> form.
    if let Some((_, inner)) =
        proc.out_local_vars.iter().find(|(k, _)| norm(k) == recv_norm || snake_to_camel(k) == recv)
    {
        return Some(inner.trim_start_matches("AtomicReference<").trim_end_matches('>').to_string());
    }
    // Plain local already declared AtomicReference<T>.
    if let Some(t) =
        proc.local_vars.iter().find(|(k, _)| norm(k) == recv_norm || snake_to_camel(k) == recv).map(|(_, t)| t)
    {
        if let Some(inner) = t.strip_prefix("AtomicReference<").and_then(|s| s.strip_suffix('>')) {
            return Some(inner.to_string());
        }
    }
    None
}

fn is_out_param(name: &str, proc: &ProcedureInfo) -> bool {
    // Already-dereferenced or call expressions (e.g. `x.get()`) are not param names;
    // matching them would make coerce_arg_to_type recurse forever appending `.get()`.
    if name.contains('(') {
        return false;
    }
    let base_name = if name.contains('.') { name.split('.').next().unwrap() } else { name };
    let bn = base_name.to_lowercase().replace("_", "");
    proc.parameters.iter().any(|p| p.name.to_lowercase().replace("_", "") == bn && p.is_out())
}

thread_local! {
    // Bare local vars queued by `emit_cross_pkg_call` for promotion to
    // `AtomicReference<T>`. Expr-generation code only has `&ProcedureInfo` (read-only)
    // available, so it can't write `proc.out_local_vars` directly; the caller further
    // up the stack (which holds `&mut ProcedureInfo`) drains this via
    // `take_pending_out_promotions` and applies it once statement processing settles.
    static PENDING_OUT_PROMOTIONS: std::cell::RefCell<Vec<(String, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn queue_out_promotion(var_name_lower: String, java_type: String) {
    PENDING_OUT_PROMOTIONS.with(|q| q.borrow_mut().push((var_name_lower, java_type)));
}

/// Peek whether a var has a queued (not yet applied) OUT promotion. Expr
/// rendering runs before analyze drains the queue, so arithmetic/reads of a
/// var queued by an earlier cross-package OUT-arg call must still deref it.
/// Accepts the camelCase Java name; queue keys are snake_case lowercase.
fn has_pending_out_promotion(var_camel: &str) -> bool {
    let camel_lower = var_camel.to_lowercase();
    PENDING_OUT_PROMOTIONS
        .with(|q| q.borrow().iter().any(|(v, _)| crate::naming::snake_to_camel(v).to_lowercase() == camel_lower))
}

/// Drains all pending OUT-arg promotions queued by `emit_cross_pkg_call` since the
/// last drain. Called from `analyze_procedure` once a procedure's statements are done
/// generating, to apply them onto `proc.out_local_vars`.
pub fn take_pending_out_promotions() -> Vec<(String, String)> {
    PENDING_OUT_PROMOTIONS.with(|q| q.borrow_mut().drain(..).collect())
}

/// Java expression used to pad a missing call argument for `param`'s
/// declared signature type. Mirrors the service emitter: `default null`
/// params stay boxed (→ `null`); otherwise the signature is the
/// primitive-narrowed type, so a bare `null` would not compile — numeric
/// params get `0L`/`0`, booleans `false`. Explicit DEFAULT literals are
/// rendered for the effective type (`DEFAULT 0` → `0L` on `long`,
/// `DEFAULT ''` → `""` on `String`). Issue #136-A/G.
pub(crate) fn default_padding_for_param(param: &crate::types::Parameter) -> String {
    if param.is_out() {
        // Explicit type arg: diamond inference fails in arg position (#144).
        return format!("new java.util.concurrent.atomic.AtomicReference<{}>(null)", param.java_type);
    }
    let null_default = param.default_value.as_ref().is_some_and(|d| d.trim().eq_ignore_ascii_case("null"));
    let eff = if null_default {
        param.java_type.as_str()
    } else {
        crate::generate::service::boxed_to_primitive(&param.java_type)
    };
    if let Some(dv) = param.default_value.as_deref().filter(|d| !d.trim().eq_ignore_ascii_case("null")) {
        let d_raw = dv.trim();
        // Python `_param_default_java` 对偶：带引号 DEFAULT 只在 String
        // 目标产出 Java 字符串字面量；数值目标取内层做数字判定，
        // 否则回落类型默认值（`DEFAULT ''` on NUMBER → `0L`，不是 `""`）。
        let quoted = d_raw.len() >= 2 && d_raw.starts_with('\'') && d_raw.ends_with('\'');
        let unquoted;
        let d = if quoted {
            unquoted = d_raw[1..d_raw.len() - 1].replace("''", "'");
            unquoted.as_str()
        } else {
            d_raw
        };
        if eff == "String" {
            let inner = if quoted { d } else { d_raw };
            return format!("\"{}\"", inner.replace('\\', "\\\\").replace('"', "\\\""));
        }
        if eff == "long" {
            return if d.chars().all(|c| c.is_ascii_digit() || c == '-') && !d.is_empty() {
                format!("{}L", d)
            } else {
                "0L".into()
            };
        }
        if eff == "int" {
            return if d.chars().all(|c| c.is_ascii_digit() || c == '-') && !d.is_empty() {
                d.to_string()
            } else {
                "0".into()
            };
        }
        if eff == "double" {
            return if d.chars().all(|c| c.is_ascii_digit() || c == '-' || c == '.') && !d.is_empty() {
                format!("{}d", d)
            } else {
                "0.0".into()
            };
        }
        if eff == "float" {
            return if d.chars().all(|c| c.is_ascii_digit() || c == '-' || c == '.') && !d.is_empty() {
                format!("{}f", d)
            } else {
                "0.0f".into()
            };
        }
        if eff.contains("BigDecimal") {
            return if d.chars().all(|c| c.is_ascii_digit() || c == '-' || c == '.') && !d.is_empty() {
                format!("new java.math.BigDecimal(\"{}\")", d)
            } else {
                "java.math.BigDecimal.ZERO".into()
            };
        }
        if eff == "boolean" {
            return if d.eq_ignore_ascii_case("true") { "true".into() } else { "false".into() };
        }
        return "null".into();
    }
    match eff {
        "long" => "0L".into(),
        "int" => "0".into(),
        "boolean" => "false".into(),
        "double" => "0.0".into(),
        "float" => "0.0f".into(),
        _ => "null".into(),
    }
}

/// `.get()`-unwrap a call argument that is the caller's own OUT/IN-OUT param
/// or an already-promoted OUT local (both are `AtomicReference<T>` on this
/// side). Issue #136-C: passing such an arg to a callee's plain IN parameter
/// must dereference it — the bare `AtomicReference` does not compile against
/// `String`/`Long`/etc.
fn unwrap_out_arg(a: &str, proc: &ProcedureInfo) -> String {
    if is_out_param(a, proc)
        || proc
            .out_local_vars
            .iter()
            .any(|(k, _)| k.to_lowercase().replace("_", "") == a.to_lowercase().replace("_", ""))
    {
        format!("{}.get()", a)
    } else {
        a.to_string()
    }
}

/// Render a cross-package service call: IN arguments are coerced to the callee's
/// declared param type (mirrors the is_self_call branch); OUT/IN-OUT arguments are
/// either passed through unchanged (already `AtomicReference<T>` on this side — the
/// caller's own OUT param, or a local var already promoted) or, if they're a bare
/// local variable declared with a plain type (e.g. `String vName = null;`), queued
/// for promotion to `AtomicReference<T>` via `queue_out_promotion` (see below) so the
/// callee's `AtomicReference<T>` signature type-checks. `target_params` is `None`
/// when the callee's params couldn't be resolved, which falls back to `.get()`-only
/// unwrapping (no coercion, no promotion — can't know the callee's OUT-ness).
/// Shared OUT/IN-OUT argument lowering for cross-package AND same-package
/// (`this.`) calls — see `emit_cross_pkg_call` for the full contract.
fn promote_or_pass_through_arg(a: &str, java_type: &str, proc: &ProcedureInfo) -> String {
    // Already-`AtomicReference` args (caller's own OUT param or promoted
    // local) pass through — UNLESS the wrapper's generic argument differs
    // from the callee slot's (e.g. caller `AtomicReference<Long>` into a
    // callee `AtomicReference<String>` param). Rewrap with the dereferenced
    // value coerced through the standard matrix (issue #136 batch-4 F3).
    let caller_inner: Option<String> = if is_out_param(a, proc) {
        let bn = a.split('.').next().unwrap_or(a).to_lowercase().replace("_", "");
        proc.parameters
            .iter()
            .find(|p| p.is_out() && p.name.to_lowercase().replace("_", "") == bn)
            .map(|p| p.java_type.clone())
    } else {
        proc.out_local_vars
            .iter()
            .find(|(k, _)| k.to_lowercase().replace("_", "") == a.to_lowercase().replace("_", ""))
            .map(|(_, t)| t.clone())
    };
    if let Some(inner) = caller_inner {
        if inner != java_type {
            let coerced = coerce_arg_to_type(&format!("{}.get()", a), java_type, proc);
            // Issue #144 batch4c: 显式类型参数 + TODO-stub 类型保真
            // (Python `_plan_out_arg` fallback 对偶)。
            let slot_inner = java_type.trim_start_matches("AtomicReference<").trim_end_matches('>').trim().to_string();
            let coerced =
                if (coerced.contains("TOBEFIX") || coerced.contains("TODO: implement")) && !slot_inner.is_empty() {
                    todo_stub_typed(&coerced, &slot_inner)
                } else {
                    coerced
                };
            return format!("new java.util.concurrent.atomic.AtomicReference<{}>({})", slot_inner, coerced);
        }
        return a.to_string();
    }
    let trimmed = a.trim();
    if !trimmed.contains('.') && !trimmed.contains('(') {
        if let Some(vname) = proc.local_vars.keys().find(|v| snake_to_camel(v) == trimmed) {
            queue_out_promotion(vname.to_lowercase(), java_type.to_string());
        }
    }
    a.to_string()
}

fn emit_cross_pkg_call(
    cross_pkg_svc: &str,
    method: &str,
    jargs: Vec<String>,
    target_params: Option<&[crate::types::Parameter]>,
    proc: &ProcedureInfo,
) -> String {
    let unwrap_if_out = |a: &str| unwrap_out_arg(a, proc);

    // Handle an OUT/IN-OUT argument of the callee. Already-AtomicReference args
    // (caller's own OUT param, or already-promoted local) pass through unchanged.
    // A bare local variable (no `.`, no `(`) that isn't yet an AtomicReference gets
    // queued for promotion (see `queue_out_promotion`) and is passed by reference
    // as-is — no `.get()`, since after promotion it *is* an AtomicReference.
    // Anything else (expressions, Map access, etc.) is left untouched — we can't
    // safely rewrite it here.
    let promote_or_pass_through = |a: &str, java_type: &str| promote_or_pass_through_arg(a, java_type, proc);

    let mut x_args: Vec<String> = Vec::new();
    if let Some(params) = target_params {
        // Iterate the callee's declared params positionally: jargs[i]
        // corresponds to params[i]. Params dropped from the Java signature
        // (refcursor OUT) skip BOTH the param and its call-site argument.
        for (i, param) in params.iter().enumerate() {
            if param.dropped_from_signature() {
                continue;
            }
            match jargs.get(i) {
                Some(a) if param.is_out() => x_args.push(promote_or_pass_through(a, &param.java_type)),
                // Issue #136-C: an IN parameter still needs the caller-side OUT
                // wrapper (`AtomicReference<T>`) dereferenced before coercion —
                // `coerce_arg_to_type` alone passes `pCode` through unchanged.
                Some(a) => x_args.push(coerce_arg_to_type(&unwrap_if_out(a), &param.java_type, proc)),
                None => x_args.push(default_padding_for_param(param)),
            }
        }
        // Surplus call-site args beyond the callee's param list cannot map to
        // a parameter — pass them through unwrapped (pre-#136 behaviour for
        // unresolved arity; selection upstream should prevent this).
        for a in jargs.iter().skip(params.len()) {
            x_args.push(unwrap_if_out(a));
        }
    } else {
        x_args = jargs.iter().map(|a| unwrap_if_out(a)).collect();
    }

    format!("{}.{}({})", cross_pkg_svc, method, x_args.join(", "))
}

/// Issue #144 batch5f (Python `_is_primitive_producing` 对偶): 文本级原始
/// 类型产出判定 —— `.size()/.length()/.indexOf(...)` 等方法调用、算术
/// 表达式、parseXxx、((Number) 强转、Math.* 均产出 primitive。用于
/// compareTo/unary/assign 处决定是否需要 BigDecimal.valueOf/Number 解箱。
fn is_primitive_producing(expr: &str) -> bool {
    let s = expr.trim();
    if s.is_empty() {
        return false;
    }
    let num_lit = regex::Regex::new(r"^-?\d+(\.\d+)?[dDfFlL]?$").unwrap();
    if num_lit.is_match(s) {
        return true;
    }
    if regex::Regex::new(r"^\(?(double|int|long|float)\b").unwrap().is_match(s) {
        return true;
    }
    let core = s.trim_end_matches(')').trim_end_matches('(');
    if regex::Regex::new(r"\.(intValue|longValue|doubleValue|floatValue)$").unwrap().is_match(core) {
        return true;
    }
    // _PRIMITIVE_METHOD_RE 对偶：方法名 + 无嵌套括号实参。
    let prim_method = regex::Regex::new(
        r"\.(length|size|indexOf|lastIndexOf|compareTo|compareToIgnoreCase|hashCode|charAt|codePointAt|ordinal|getTime|getId|getIndex|getCount|getLength|currentTimeMillis|nanoTime)\s*\([^()]*\)",
    )
    .unwrap();
    if prim_method.is_match(s) {
        return true;
    }
    if regex::Regex::new(r"(Double|Float|Long|Integer)\.parse(Double|Float|Long|Int)\s*\(").unwrap().is_match(s) {
        return true;
    }
    if s.contains("((Number)") {
        return true;
    }
    if regex::Regex::new(r"Math\.\w+\s*\(").unwrap().is_match(s) {
        return true;
    }
    // 字符串字面量掩码后再做算术/方法判定（"a+b" 不算数值运算）。
    let s_no_strings = regex::Regex::new(r#""[^"]*""#).unwrap().replace_all(s, "\"\"").to_string();
    if regex::Regex::new(r"\s[*\/]\s").unwrap().is_match(&s_no_strings) {
        return true;
    }
    if regex::Regex::new(r"\s[+\-]\s").unwrap().is_match(&s_no_strings)
        && (regex::Regex::new(r"\.(doubleValue|longValue|intValue|floatValue|getTime)\(\)")
            .unwrap()
            .is_match(&s_no_strings)
            || regex::Regex::new(r"parse(Double|Long|Int|Float)\(").unwrap().is_match(&s_no_strings)
            || s_no_strings.contains("((Number)")
            || s_no_strings.contains("Math.")
            || prim_method.is_match(&s_no_strings))
    {
        return true;
    }
    // batch5f: 方法名级宽松判定 —— 嵌套实参（indexOf(String.valueOf(x.get(..)))）
    // 匹配不到 `\([^()]*\)` 形态。
    regex::Regex::new(
        r"\.(indexOf|lastIndexOf|size|length|intValue|longValue|doubleValue|floatValue|compareTo|compareToIgnoreCase|hashCode|charAt|codePointAt|ordinal|getTime|getId|getIndex|getCount|getLength|currentTimeMillis|nanoTime)\s*\(",
    )
    .unwrap()
    .is_match(&s_no_strings)
}

/// Issue #144 batch5f (Python `_bare_var_decl_type` 对偶): 裸标识符表达式的
/// 声明 Java 类型（local_vars/parameters，camel 对齐）。
fn bare_var_decl_type(expr: &str, proc: &ProcedureInfo) -> String {
    let m = regex::Regex::new(r"^(\w+)$").unwrap();
    let Some(caps) = m.captures(expr.trim()) else { return String::new() };
    let vn = &caps[1];
    let vn_lower = vn.to_lowercase();
    if let Some(t) = proc.local_vars.get(&vn_lower) {
        return t.clone();
    }
    for (vn2, vt) in &proc.local_vars {
        if crate::naming::snake_to_camel(vn2) == vn {
            return vt.clone();
        }
    }
    for p in &proc.parameters {
        if crate::naming::snake_to_camel(&p.name) == vn || p.name == vn {
            return p.java_type.clone();
        }
    }
    String::new()
}

/// Issue #144 batch5f (Python `_to_int_cast` 对偶): int 上下文的安全强转 —
/// 裸装箱变量走 `.intValue()`（Number 公有方法），原始类型/复合表达式维持
/// `(int)(...)`（`(int)(Long)` 对装箱类型不合法）。
fn to_int_cast(expr: &str, proc: &ProcedureInfo) -> String {
    let s = expr.trim();
    const BOXED_NUM: [&str; 9] = [
        "Long",
        "Integer",
        "java.math.BigDecimal",
        "Double",
        "Float",
        "java.lang.Long",
        "java.lang.Integer",
        "java.lang.Double",
        "java.lang.Float",
    ];
    let decl = bare_var_decl_type(s, proc);
    if !decl.is_empty() {
        if matches!(decl.as_str(), "long" | "int" | "double" | "float" | "short" | "byte") {
            return format!("(int)({})", expr);
        }
        if BOXED_NUM.contains(&decl.as_str()) {
            return format!("{}.intValue()", s);
        }
        if decl == "Object" || decl.contains("Number") {
            return format!("((Number) ({})).intValue()", s);
        }
        return format!("(int)({})", expr);
    }
    format!("(int)({})", expr)
}

/// SUBSTR/SUBSTRING position & length args: String/Object-typed operands
/// need numeric coercion (`(pStart) - 1` on a String does not compile) —
/// route them through the `_toInteger` helper. Numeric exprs keep the
/// existing `might_be_long`/`to_int_cast` path.
fn substr_index_cast(expr: &str, proc: &ProcedureInfo) -> String {
    let decl = bare_var_decl_type(expr.trim(), proc);
    if decl == "String" || decl == "java.lang.String" || decl == "Object" || decl == "java.lang.Object" {
        return format!("_toInteger({})", expr);
    }
    if might_be_long(expr, proc) {
        to_int_cast(expr, proc)
    } else {
        format!("({})", expr)
    }
}

fn might_be_long(expr: &str, proc: &ProcedureInfo) -> bool {
    let stripped = expr.trim();
    // Issue #144 batch5f: Python `_might_be_long` 亦将 BigDecimal 变量视作
    // 可能 long（substr/instr 的 int 上下文强转需要 `.intValue()` 安全形态）。
    for (var_name, var_type) in &proc.local_vars {
        if crate::naming::snake_to_camel(var_name) == stripped {
            return var_type == "Long" || var_type == "long" || var_type.contains("BigDecimal");
        }
    }
    if stripped.contains(" + ") || stripped.contains(" - ") || stripped.contains(" * ") || stripped.contains(" / ") {
        for (var_name, var_type) in &proc.local_vars {
            let camel = crate::naming::snake_to_camel(var_name);
            if stripped.contains(&camel) && (var_type == "Long" || var_type == "long") {
                return true;
            }
        }
    }
    false
}

pub(crate) fn get_column_ref_name(expr: &ogsql_parser::ast::Expr) -> Option<String> {
    use ogsql_parser::ast::Expr;
    match expr {
        Expr::ColumnRef(name) | Expr::PlVariable(name) => Some(name.join(".")),
        _ => None,
    }
}

fn expr_to_java_impl(expr: &ogsql_parser::ast::Expr, proc: &ProcedureInfo) -> String {
    use ogsql_parser::ast::Expr;
    match expr {
        Expr::Literal(lit) => literal_to_java(lit),
        Expr::ColumnRef(name) => resolve_column_ref(&name.join("."), proc),
        Expr::PlVariable(name) => resolve_column_ref(&name.join("."), proc),
        Expr::BinaryOp { left, op, right } => binary_op_to_java(left, op, right, proc),
        Expr::UnaryOp { op, expr } => unary_op_to_java(op, expr, proc),
        Expr::FunctionCall { name, args, .. } => function_call_to_java(&name.join("."), args, proc),
        Expr::SpecialFunction { name, args, .. } => special_function_to_java(name, args, proc),
        Expr::IsNull { expr, negated } => {
            let inner = expr_to_java(expr, proc);
            // A primitive-typed parameter can never be null — `prim == null`
            // does not compile, so fold at generation time (postprocess
            // migration: primitive == null -> false, != null -> true).
            if is_primitive_emitted_param(&inner, proc) {
                return if *negated { "true".to_string() } else { "false".to_string() };
            }
            if *negated {
                format!("{} != null", inner)
            } else {
                format!("{} == null", inner)
            }
        }
        Expr::IsBoolean { expr, value, negated } => {
            let inner = expr_to_java(expr, proc);
            match (*value, *negated) {
                (true, false) => format!("Boolean.TRUE.equals({})", inner),
                (true, true) => format!("!Boolean.TRUE.equals({})", inner),
                (false, false) => format!("Boolean.FALSE.equals({})", inner),
                (false, true) => format!("!Boolean.FALSE.equals({})", inner),
            }
        }
        Expr::InList { expr, list, negated } => {
            let left = expr_to_java(expr, proc);
            let items: Vec<String> = list.iter().map(|e| expr_to_java(e, proc)).collect();
            let arr = format!("Arrays.asList({})", items.join(", "));
            if *negated {
                format!("!{}.contains({})", arr, left)
            } else {
                format!("{}.contains({})", arr, left)
            }
        }
        Expr::Like { expr, pattern, negated, .. } => like_to_java(expr, pattern, *negated, proc),
        Expr::TypeCast { expr, type_name, .. } => type_cast_to_java(expr, &format!("{:?}", type_name), proc),
        Expr::Case { operand, whens, else_expr } => case_to_java(operand, whens, else_expr, proc),
        Expr::Parenthesized(inner) => format!("({})", expr_to_java(inner, proc)),
        Expr::Between { expr, low, high, negated } => {
            let _e = expr_to_java(expr, proc);
            let _lo = expr_to_java(low, proc);
            let _hi = expr_to_java(high, proc);
            let ge = binary_op_to_java(expr, ">=", low, proc);
            let le = binary_op_to_java(expr, "<=", high, proc);
            // `ge`/`le` are null-propagating `(Boolean) null` ternaries —
            // `&&` would unbox-NPE; `_and3` preserves 3VL (issue #192 r3).
            if *negated {
                format!("_not3(_and3({}, {}))", ge, le)
            } else {
                format!("_and3({}, {})", ge, le)
            }
        }
        Expr::Exists(_) => "/* EXISTS */ true".into(),
        Expr::Subquery(_) => "null".into(),
        // PR #143 review (Python parity): subquery predicates must fail
        // loudly at runtime instead of degrading to a legal-but-wrong
        // literal. Emits a call to the service's _unsupportedScalarSublink
        // helper, which throws UnsupportedOperationException.
        Expr::ScalarSublink { .. } | Expr::InSubquery { .. } => {
            let proc_id = format!("{}.{}", proc.package, proc.proc_name);
            format!("_unsupportedScalarSublink({})", java_string_literal(&proc_id))
        }
        Expr::QualifiedStar(_) => "null".into(),
        Expr::Parameter(_n) => "null".to_string(),
        Expr::MyBatisParam(p) => format!("#{{{}}}", p),
        Expr::MyBatisRawExpr(e) => format!("${{{}}}", e),
        Expr::Array(items) => {
            let java_items: Vec<String> = items.iter().map(|e| expr_to_java(e, proc)).collect();
            format!("new Object[]{{{}}}", java_items.join(", "))
        }
        Expr::Subscript { object, lower, upper, is_slice } => {
            if *is_slice {
                // Array slice: obj[lower:upper] — not common in PL/pgSQL→Java
                let lo = lower.as_ref().map(|e| expr_to_java(e, proc)).unwrap_or_else(|| "0".into());
                let hi = upper.as_ref().map(|e| expr_to_java(e, proc)).unwrap_or_else(|| "obj.size()".into());
                format!("{}.subList(({}) - 1, {})", expr_to_java(object, proc), lo, hi)
            } else {
                // Single index: obj[i] → obj.get(i). Record/composite shim
                // list fields are PL/pgSQL 1-based arrays → get(i - 1).
                let idx =
                    lower.as_ref().or(upper.as_ref()).map(|e| expr_to_java(e, proc)).unwrap_or_else(|| "0".into());
                // Issue #153: `List.get(T)` needs int — the generic-<T> stub
                // must be unboxed through Number (it throws anyway).
                let idx = if idx.contains("fluxgaussUnresolvedFn(") {
                    format!("Integer.parseInt(String.valueOf({}))", idx)
                } else {
                    idx
                };
                let obj_java = expr_to_java(object, proc);
                // Issue #136 batch-4 F4: `null.get(i)` does not compile —
                // degrade unresolved/null receivers to a compile-safe marker.
                if obj_java.trim() == "null" || is_nullish_java_expr(&obj_java) {
                    return "/* TOBEFIX: subscript on unresolved/null receiver */ null".into();
                }
                // Issue #153: a TOBEFIX receiver (e.g. the unresolved-fn
                // throwing stub) cannot be dereferenced bare — cast-wrap it
                // as List so `.get(idx)` compiles AND the stub still throws.
                let obj_java = if obj_java.contains("TOBEFIX") {
                    format!("((java.util.List<Object>) ({}))", obj_java)
                } else {
                    obj_java
                };
                if record_list_field_access(object, proc) {
                    // `coll_idx_java` null-guards the index (issue #192 r3)
                    // and handles the 1-based `- 1` shift uniformly.
                    format!("{}.get({} - 1)", obj_java, coll_idx_java(&idx, proc))
                } else {
                    format!("{}.get({})", obj_java, idx)
                }
            }
        }
        Expr::FieldAccess { object, field } => {
            let mut object_java = expr_to_java(object, proc);
            // Issue #136 batch-4 F4: `null.get("f")` does not compile.
            if object_java.trim() == "null" {
                return "/* TOBEFIX: field access on unresolved/null receiver */ null".into();
            }
            // A TOBEFIX-degraded receiver cannot be dereferenced bare —
            // cast-wrap it as a Map so the `.getOrDefault`/`.get` chain still
            // compiles. Issue #153: preserve the expression inside the cast
            // (unlike the old typed-null substitution) so the unresolved-fn
            // throwing stub still fails at runtime instead of going silent.
            if object_java.contains("TOBEFIX") {
                object_java = format!("((java.util.Map<String, Object>) ({}))", object_java);
            }
            // Review #129 §4.3: `coll(i).field` reads must be gated on the
            // collection's element type — scalar elements (List<Long> etc.)
            // have no fields and `.getOrDefault` on them is a javac error;
            // Object/? elements need an explicit Map cast to compile.
            match coll_field_access_elem(object, proc) {
                Some(CollElem::Scalar) => {
                    return "/* TOBEFIX: coll(i).field — collection element type is not a record map */ null".into();
                }
                Some(CollElem::Unknown) => {
                    object_java = format!("((java.util.Map<String, Object>) ({}))", object_java);
                }
                _ => {}
            }
            let camel = snake_to_camel(field);
            let raw = if camel != field.to_lowercase() {
                format!(
                    "{}.getOrDefault(\"{}\", {}.get(\"{}\"))",
                    object_java,
                    camel,
                    object_java,
                    field.to_lowercase()
                )
            } else {
                format!("{}.get(\"{}\")", object_java, camel)
            };
            // composite_type_shims / %ROWTYPE / record params: the map slot
            // holds Object — route through typed_rowtype_field so scalar
            // fields (Long/Integer/BigDecimal/Timestamp/Boolean/String/...)
            // get their declared-type cast/null-safe unbox, not just List<>.
            // Issue #144 R1-R1 (PR #145 review, gh_comment 4731279915):
            // previously only List<> fields were cast, leaving scalar reads
            // as raw Object (Object.compareTo / Object→Boolean assignment
            // javac errors).
            let base_var = match object.as_ref() {
                Expr::PlVariable(n) | Expr::ColumnRef(n) => Some(n.join(".")),
                _ => None,
            };
            match base_var.as_deref() {
                Some(b) => typed_rowtype_field(raw, b, field, proc),
                None => raw,
            }
        }
        Expr::CursorAttribute { cursor, attribute } => {
            let cursor_name_raw = match cursor.as_ref() {
                Expr::ColumnRef(name) | Expr::PlVariable(name) => name.join("."),
                _ => "cursor".into(),
            };
            let cursor_name = crate::naming::snake_to_camel(&cursor_name_raw);
            // Check if the cursor variable is an OUT param (AtomicReference)
            let is_out = proc.parameters.iter().any(|p| p.name == cursor_name_raw && p.is_out())
                || proc.out_local_vars.iter().any(|(n, _)| *n == cursor_name_raw);
            match attribute {
                ogsql_parser::ast::CursorAttributeKind::RowCount => "__ROWCOUNT__".into(),
                ogsql_parser::ast::CursorAttributeKind::Found => "found".into(),
                ogsql_parser::ast::CursorAttributeKind::NotFound => "!found".into(),
                ogsql_parser::ast::CursorAttributeKind::IsOpen => {
                    if is_out {
                        format!("{}.get() != null", cursor_name)
                    } else {
                        format!("{} != null", cursor_name)
                    }
                }
                ogsql_parser::ast::CursorAttributeKind::BulkExceptions => "java.util.Collections.emptyList()".into(),
            }
        }
        Expr::Default => "null".into(),
        Expr::Prior(_) => "null".into(),
        Expr::SysDate => "new java.sql.Timestamp(System.currentTimeMillis())".into(),
        Expr::AtTimeZone { expr, zone } => {
            // `expr AT TIME ZONE zone` → rezoned Timestamp (downstream contexts
            // like DATE_TRUNC call .toInstant() on the result)
            let inner = expr_to_java(expr, proc);
            let zone_java = expr_to_java(zone, proc);
            // (#114 review minor 4): java.sql.Date.toInstant() throws
            // UnsupportedOperationException — wrap Date-typed inputs in a
            // Timestamp first (mirrors the DATE_TRUNC guard).
            let inner_ts = {
                let a = inner.trim();
                if a.starts_with("new java.sql.Date")
                    || a.starts_with("java.sql.Date.valueOf")
                    || resolve_var_java_type(a, proc)
                        .map(|t| t.contains("java.sql.Date") && !t.contains("Timestamp"))
                        .unwrap_or(false)
                {
                    format!("new java.sql.Timestamp({}.getTime())", a)
                } else {
                    inner.clone()
                }
            };
            format!(
                "java.sql.Timestamp.valueOf({}.toInstant().atZone(java.time.ZoneId.of({})).toLocalDateTime())",
                inner_ts, zone_java
            )
        }
        // XML expressions — dedicated ogsql AST variants (not FunctionCall).
        // Java side: GETSTRINGVAL semantics, i.e. the XML value as text.
        // (#verify16) previously these fell into `_ => "null"` and silently
        // dropped the expression.
        Expr::XmlConcat(exprs) => {
            if exprs.is_empty() {
                return "null".into();
            }
            let jargs: Vec<String> = exprs.iter().map(|e| expr_to_java(e, proc)).collect();
            format!("_xmlConcat({})", jargs.join(", "))
        }
        Expr::XmlParse { expr, .. } => format!("String.valueOf({})", expr_to_java(expr, proc)),
        Expr::XmlForest(items) => {
            if items.is_empty() {
                return "null".into();
            }
            // PR #143 review: XmlContent carries {expr, alias}; the alias
            // becomes the element name (<foo>abc</foo> per openGauss 5
            // ground truth). Items without an alias degrade to the raw
            // value (previous behaviour).
            let parts: Vec<String> = items
                .iter()
                .map(|c| match &c.alias {
                    Some(alias) => {
                        format!("_xmlElement({}, {})", java_string_literal(alias.as_str()), expr_to_java(&c.expr, proc))
                    }
                    None => expr_to_java(&c.expr, proc),
                })
                .collect();
            format!("_xmlConcat({})", parts.join(", "))
        }
        _ => "null".into(),
    }
}

fn java_string_literal(s: &str) -> String {
    let escaped =
        s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "\\r").replace('\t', "\\t");
    format!("\"{}\"", escaped)
}

fn literal_to_java(lit: &ogsql_parser::ast::Literal) -> String {
    use ogsql_parser::ast::Literal;
    match lit {
        Literal::Integer(n) => n.to_string(),
        Literal::Float(f) => f.clone(),
        Literal::String(s) => java_string_literal(s),
        Literal::EscapeString(s) => java_string_literal(s),
        Literal::BitString(_) => "null".into(),
        Literal::HexString(_) => "null".into(),
        Literal::NationalString(n) => java_string_literal(n),
        Literal::DollarString { body, .. } => java_string_literal(body),
        Literal::Boolean(b) => {
            if *b {
                "true".into()
            } else {
                "false".into()
            }
        }
        Literal::Null => "null".into(),
    }
}

/// Element-kind classification for `coll(i).field` reads (review #129 §4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CollElem {
    /// Element type contains Map — `.get/.getOrDefault` compile directly.
    Map,
    /// Element type is Object/?/unresolved — needs an explicit Map cast.
    Unknown,
    /// Concrete scalar element (Long, String, …) — field access is invalid.
    Scalar,
}

/// If `object` is a single-argument collection element access `coll(i)` on a
/// `List<Elem>`-typed variable/param/package-var, classify `Elem`. Returns
/// `None` for non-collection objects (records, plain vars, nested exprs).
fn coll_field_access_elem(object: &ogsql_parser::ast::Expr, proc: &ProcedureInfo) -> Option<CollElem> {
    use ogsql_parser::ast::Expr;
    let Expr::FunctionCall { name, args, .. } = object else { return None };
    if args.len() != 1 {
        return None;
    }
    let base = name.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(".");
    let base_lower = base.to_lowercase();
    let jt = proc
        .local_vars
        .get(&base_lower)
        .map(|s| s.as_str())
        .or_else(|| proc.parameters.iter().find(|p| p.name.eq_ignore_ascii_case(&base)).map(|p| p.java_type.as_str()))
        .or_else(|| proc.package_vars.get(&base_lower).map(|v| v.java_type.as_str()))
        .or_else(|| proc.out_local_vars.get(&base_lower).map(|s| s.as_str()))?;
    let t = jt.trim();
    let start = t.find('<')?;
    let end = t.rfind('>')?;
    if !t[..start].to_lowercase().contains("list") || end <= start {
        return None;
    }
    let elem = t[start + 1..end].trim();
    Some(if elem.contains("Map") {
        CollElem::Map
    } else if elem == "Object" || elem == "?" || elem.is_empty() {
        CollElem::Unknown
    } else {
        CollElem::Scalar
    })
}

fn resolve_column_ref(name: &str, proc: &ProcedureInfo) -> String {
    let lower = name.to_lowercase();
    match lower.as_str() {
        "found" => "found".into(),
        "sqlerrm" => "__SQLERRM__".into(),
        "sqlcode" => "__SQLCODE__".into(),
        "sqlstate" => "__SQLSTATE__".into(),
        "rowcount" => "__ROWCOUNT__".into(),
        "true" => "true".into(),
        "false" => "false".into(),
        "null" => "null".into(),
        "sysdate" | "current_timestamp" | "systimestamp" | "localtimestamp" => {
            "new java.sql.Timestamp(System.currentTimeMillis())".into()
        }
        "current_date" => "new java.sql.Date(System.currentTimeMillis())".into(),
        _ => {
            if name.contains('.') {
                let parts: Vec<&str> = name.splitn(2, '.').collect();
                // Check if this is a same-package variable reference (e.g. PKG_NAME.var_name)
                if parts.len() == 2 {
                    let pkg_candidate = parts[0];
                    let field_candidate = parts[1];
                    let pkg_normalized = pkg_candidate.to_lowercase().replace("_", "");
                    let proc_pkg_normalized = proc.package.to_lowercase().replace("_", "");
                    if pkg_normalized == proc_pkg_normalized {
                        let field_lower = field_candidate.to_lowercase();
                        let field_lower_no_underscore = field_lower.replace("_", "");
                        let matched = proc.package_vars.iter().find(|(k, _)| {
                            let k_lower = k.to_lowercase();
                            k_lower == field_lower || k_lower.replace("_", "") == field_lower_no_underscore
                        });
                        if let Some((_, _vi)) = matched {
                            let field_camel = crate::naming::snake_to_camel(field_candidate);
                            return format!("this.{}", field_camel);
                        }
                    }
                }
                let var_name = snake_to_camel(parts[0]);
                let field = parts[1].to_lowercase();
                let snake_base = parts[0];
                let is_out = proc.parameters.iter().any(|p| p.name == parts[0] && p.is_out());
                let base_type = proc
                    .local_vars
                    .get(&snake_base.to_lowercase())
                    .map(|s| s.as_str())
                    .or_else(|| {
                        proc.parameters
                            .iter()
                            .find(|p| p.name.eq_ignore_ascii_case(snake_base))
                            .map(|p| p.java_type.as_str())
                    })
                    .or_else(|| proc.package_vars.get(&snake_base.to_lowercase()).map(|v| v.java_type.as_str()))
                    .unwrap_or("");
                // Issue #136 batch-4 F4: a dotted reference whose base is not
                // any declared var/param/package-var would emit an undeclared
                // Java identifier (`base.getOrDefault(...)`). Cross-package
                // package-var accessors do not exist — degrade to a
                // compile-safe TOBEFIX marker instead.
                // Before degrading, check the record-field registries and the
                // shared package-var registry: `pkg_shared.counter` has an
                // empty base_type (the base is a package qualifier, not a
                // var) but the FIELD resolves in package_vars — that shape
                // must keep the legacy getOrDefault form (issue #38).
                let base_resolvable = !base_type.is_empty()
                    || proc.rowtype_field_types.contains_key(&snake_base.to_lowercase())
                    || proc.param_rowtype_fields.contains_key(&snake_base.to_lowercase())
                    || proc.package_vars.contains_key(&parts[1].to_lowercase())
                    || proc.package_vars.keys().any(|k| k.eq_ignore_ascii_case(parts[1]));
                if !base_resolvable {
                    // Issue #136 corpus: `known_pkg.var` where the base is
                    // another package's name and the field is its package-level
                    // variable → `<pkg>Service.<var>`.
                    if let Some(access) = cross_pkg_var_access(proc, parts[0], parts[1]) {
                        return access;
                    }
                    return format!(
                        "/* TOBEFIX: unresolved ref {}.{} - caller={}:{} */ null",
                        flatten_comment(parts[0]),
                        flatten_comment(parts[1]),
                        flatten_comment(&proc.source_file),
                        flatten_comment(&proc.proc_name)
                    );
                }
                if field == "count" {
                    // Map-backed collections (varchar_table/map_object 族)
                    // count entries via Map.size() — a `(List)` cast would
                    // CCE at runtime. List/Object keep the legacy cast form.
                    if base_type.contains("Map") {
                        return format!("({}).size()", var_name);
                    }
                    return format!("((java.util.List<?>) {}).size()", var_name);
                }
                // Issue #124: collection pseudo-attributes FIRST/LAST return
                // the boundary index (1-based); NULL on empty collections.
                if base_type.contains("List") && (field == "first" || field == "last") {
                    let lb = if is_out { format!("{}.get()", var_name) } else { var_name.clone() };
                    return if field == "first" {
                        format!("(({}).isEmpty() ? null : java.lang.Long.valueOf(1))", lb)
                    } else {
                        format!("(({}).isEmpty() ? null : java.lang.Long.valueOf(({}).size()))", lb, lb)
                    };
                }
                let field_camel = snake_to_camel(parts[1]);
                let map_base = if is_out {
                    format!("{}.get()", var_name)
                } else if base_type.contains("Map") {
                    var_name.clone()
                } else if base_type == "Object" || base_type.is_empty() {
                    format!("((java.util.Map<String, Object>) {})", var_name)
                } else {
                    var_name.clone()
                };
                if field_camel != parts[1] {
                    let raw =
                        format!("{}.getOrDefault(\"{}\", {}.get(\"{}\"))", map_base, field_camel, map_base, parts[1]);
                    typed_rowtype_field(raw, snake_base, parts[1], proc)
                } else {
                    let raw = format!("{}.get(\"{}\")", map_base, field_camel);
                    typed_rowtype_field(raw, snake_base, parts[1], proc)
                }
            } else {
                let camel = snake_to_camel(name);
                let is_out = proc.parameters.iter().any(|p| p.name == name && p.is_out() && !p.is_refcursor());
                if is_out {
                    return format!("{}.get()", camel);
                }
                let name_lower = name.to_lowercase().replace("_", "");
                let param_match = proc.parameters.iter().find(|p| p.name.to_lowercase().replace("_", "") == name_lower);
                if let Some(p) = param_match {
                    // Issue #136-B: refcursor OUT params are promoted to a List
                    // return and removed from the signature — a read degrades
                    // to `null` (the cursor is never a readable value anyway).
                    if p.is_refcursor() {
                        return "null".to_string();
                    }
                    let param_camel = snake_to_camel(&p.name);
                    if p.is_out() {
                        return format!("{}.get()", param_camel);
                    }
                    return param_camel;
                }
                // Local variable / package variable declarations always shadow a same-named
                // function (PL/SQL scoping semantics): if the bare name is a declared
                // variable, never divert into function resolution below — no name-prefix
                // heuristic (func_/fn_) is consulted anywhere in this branch (Task 5).
                let name_key = name.to_lowercase().replace('_', "");
                let is_declared_var = proc.local_vars.contains_key(&name.to_lowercase())
                    || proc.local_vars.keys().any(|k| k.to_lowercase().replace('_', "") == name_key)
                    || proc.package_vars.keys().any(|k| k.to_lowercase().replace('_', "") == name_key);
                if !is_declared_var {
                    // Issue #136 corpus: a bare identifier naming a known
                    // package whose package vars include a same-named var
                    // (`pkg_inst_crossday_deal` shape) → `<pkg>Service.<var>`.
                    if let Some(access) = cross_pkg_self_var_access(proc, name) {
                        return access;
                    }
                    // 函数注册表判定（无前缀启发式，Task 5）：同包零参兄弟 → this.fn()；
                    // 跨包零参且候选唯一 → svcVar.fn()；否则 TOBEFIX + null（Task 6）
                    // （不区分"注册表未命中"与"命中但歧义"——两者都不是可安全生成的函数调用）。
                    let method_name = crate::naming::java_method_name(name);
                    if proc
                        .package_proc_params
                        .get(&method_name)
                        .is_some_and(|overloads| overloads.iter().any(|ps| ps.is_empty()))
                    {
                        return format!("this.{}()", method_name);
                    }
                    // Check if it exists in another package (cross-package call)
                    if let Some(candidates) = proc.all_proc_params.get(&method_name) {
                        let proc_pkg_lower = proc.package.to_lowercase();
                        let cross: Vec<&GlobalFnEntry> = candidates
                            .iter()
                            .filter(|e| e.params.is_empty() && e.package.to_lowercase() != proc_pkg_lower)
                            .collect();
                        if cross.len() == 1 {
                            return format!("{}.{}()", cross[0].svc_var, method_name);
                        }
                    }
                    // 裸名既不是参数/局部变量/包变量，也不是任何已知函数 → TOBEFIX + null（编译安全）
                    return format!(
                        "/* TOBEFIX: unresolved name {}(no args) - pkg=?, caller={}:{} */ null",
                        flatten_comment(name),
                        flatten_comment(&proc.source_file),
                        flatten_comment(&proc.proc_name)
                    );
                }
                camel
            }
        }
    }
}

pub(crate) fn is_bigdecimal_var(expr_str: &str, proc: &ProcedureInfo) -> bool {
    let name = expr_str.trim();
    let mut base = name.split(['.', '(']).next().unwrap_or(name);
    // Parenthesised receivers like `(vAmt).negate()` yield an empty base —
    // strip the paren and re-split so the var lookup still fires.
    if base.is_empty() {
        base = name.trim_start_matches('(').split(['.', ')', '(']).next().unwrap_or(name);
    }
    // A var promoted to `AtomicReference<T>` for OUT-arg use is declared with
    // the PROMOTED inner type — that is the authoritative runtime type, so it
    // must win over the local_vars entry (which may still say BigDecimal
    // while the wrapper holds Long: `AR<Long>.get().multiply(...)` fails).
    let base_cmp = base.to_lowercase().replace("_", "");
    for (k, v) in &proc.out_local_vars {
        if k.to_lowercase().replace("_", "") == base_cmp {
            return v.contains("BigDecimal");
        }
    }
    // Direct lookup (snake_case key)
    if let Some(ty) = proc.local_vars.get(&base.to_lowercase()) {
        return ty.contains("BigDecimal");
    }
    // Reverse lookup: local_vars keys are snake_case, but expr may produce camelCase
    let base_lower = base.to_lowercase().replace("_", "");
    for (var_name, var_type) in &proc.local_vars {
        let var_lower = var_name.to_lowercase().replace("_", "");
        if var_lower == base_lower {
            return var_type.contains("BigDecimal");
        }
    }
    for p in &proc.parameters {
        let p_lower = p.name.to_lowercase().replace("_", "");
        if p_lower == base_lower || crate::naming::snake_to_camel(&p.name) == base {
            return p.java_type.contains("BigDecimal");
        }
    }
    // Check if expression is a .get() call on a Map variable whose field type is BigDecimal
    if let Some(dot_get_pos) = name.find(".get(") {
        let var_part = &name[..dot_get_pos];
        // Try the variable part against custom_types fields
        let var_lower = var_part.to_lowercase();
        for custom_type in proc.custom_types.values() {
            for (field_name, field_type) in &custom_type.fields {
                if field_name.to_lowercase() == var_lower {
                    return field_type.contains("BigDecimal");
                }
            }
        }
    }
    if name.starts_with("Math.") {
        return false;
    }
    // double arithmetic that merely nests BigDecimal.doubleValue() args
    if name.contains("Math.")
        && name.chars().next().map(|c| c.is_ascii_digit() || c == '(' || c == '-').unwrap_or(false)
        && !name.starts_with("java.math.BigDecimal")
        && !name.starts_with("new java.math.BigDecimal")
    {
        return false;
    }
    if name.starts_with("new java.math.BigDecimal") || name.starts_with("java.math.BigDecimal.valueOf") {
        return true;
    }
    // Check if expression already contains BigDecimal method calls (intermediate result)
    if name.contains(".multiply(")
        || name.contains(".add(")
        || name.contains(".subtract(")
        || name.contains(".divide(")
        || (name.contains(".abs(") && !name.contains("Math.abs("))
        || name.contains(".setScale(")
    {
        return true;
    }
    if let Some(vi) = proc.package_vars.get(base) {
        return vi.java_type.contains("BigDecimal");
    }
    let base_lower_for_pkg = base.to_lowercase().replace("_", "");
    for (var_name, var_info) in &proc.package_vars {
        let var_lower = var_name.to_lowercase().replace("_", "");
        if var_lower == base_lower_for_pkg || crate::naming::snake_to_camel(var_name) == base {
            return var_info.java_type.contains("BigDecimal");
        }
    }
    false
}

/// Issue #192: `receiver.bdMethod(...)` on a receiver that can hold SQL
/// NULL must propagate NULL (PL semantics) instead of NPE-ing. Only applied
/// when the receiver is call-free so the duplicated null check is pure.
fn null_safe_bd_call(receiver: &str, call: String, proc: &ProcedureInfo) -> String {
    if expr_may_be_null_java(receiver, proc) {
        format!("(java.util.Objects.isNull({}) ? null : {})", receiver.trim(), call)
    } else {
        call
    }
}

fn wrap_bigdecimal(expr: &str, already_bd: bool, proc: &ProcedureInfo) -> String {
    if already_bd {
        return expr.to_string();
    }
    let trimmed = expr.trim();
    if is_nullish_java_expr(trimmed) {
        return "java.math.BigDecimal.ZERO".to_string();
    }
    // Issue #192: null-propagating ternaries `((g) ? null : (x))` must keep
    // their NULL branch — `BigDecimal.valueOf(ternary)` has no overload for
    // the boxed/null result. Convert only the value branch instead.
    let t = strip_outer_parens_all(trimmed);
    if has_top_level_question(t) {
        if let Some((cond, then, els)) = split_top_level_ternary(t) {
            if then == "null" {
                return format!("({} ? null : ({}))", cond, wrap_bigdecimal(els, already_bd, proc));
            }
            if els == "null" {
                return format!("({} ? ({}) : null)", cond, wrap_bigdecimal(then, already_bd, proc));
            }
        }
    }
    if trimmed.starts_with("new java.math.BigDecimal") {
        return trimmed.to_string();
    }
    if looks_bd_expr(trimmed) {
        return trimmed.to_string();
    }
    if call_expr_return_type(trimmed, proc).is_some_and(|t| t.contains("BigDecimal")) {
        return trimmed.to_string();
    }
    // Unwrap AtomicReference vars promoted for OUT arg usage (type-aware:
    // String-typed refs hold numeric text and need Long.parseLong, not .longValue()).
    let trimmed_lower = trimmed.to_lowercase();
    let ar_type = proc
        .out_local_vars
        .iter()
        .find(|(k, _)| k.to_lowercase().replace("_", "") == trimmed_lower.replace("_", ""))
        .map(|(_, v)| v.clone())
        .or_else(|| {
            proc.parameters
                .iter()
                .find(|p| p.is_out() && p.name.to_lowercase().replace("_", "") == trimmed_lower.replace("_", ""))
                .map(|p| p.java_type.clone())
        });
    if let Some(t) = ar_type {
        if t.contains("String") {
            return format!(
                "java.math.BigDecimal.valueOf({}.get() != null ? Long.parseLong({}.get()) : 0L)",
                trimmed, trimmed
            );
        }
        return format!("java.math.BigDecimal.valueOf({}.get().longValue())", trimmed);
    }
    if trimmed.starts_with("Math.") {
        return format!("java.math.BigDecimal.valueOf({})", java_int_lit(trimmed));
    }
    if dot_get_at_top_level(trimmed) {
        // For arithmetic expressions, BigDecimal.valueOf() with the raw expression works
        // because the result is primitive long/double. The (Number) cast + .doubleValue()
        // pattern would bind the cast to the first operand only (Java precedence).
        if trimmed.contains(" * ") || trimmed.contains(" + ") || trimmed.contains(" - ") || trimmed.contains(" / ") {
            format!("java.math.BigDecimal.valueOf({})", java_int_lit(trimmed))
        } else {
            // String-typed AtomicReference deref: `(Number) str` is an inconvertible cast —
            // parse the numeric text instead.
            let base = trimmed.trim_end_matches(".get()").trim();
            let base_is_string_ar = proc.out_local_vars.iter().any(|(k, v)| {
                k.to_lowercase().replace("_", "") == base.to_lowercase().replace("_", "") && v.contains("String")
            }) || proc.parameters.iter().any(|p| {
                p.is_out()
                    && p.name.to_lowercase().replace("_", "") == base.to_lowercase().replace("_", "")
                    && p.java_type.contains("String")
            });
            if base_is_string_ar {
                return format!(
                    "java.math.BigDecimal.valueOf({}.get() != null ? Long.parseLong({}.get()) : 0L)",
                    base, base
                );
            }
            // `BigDecimal.valueOf(double)` does not exist — route the Object
            // read through its string form so decimals survive and any
            // numeric holder (Long/BigDecimal/String) converts.
            format!("new java.math.BigDecimal(String.valueOf({}))", trimmed)
        }
    } else if trimmed.chars().all(|c| c.is_ascii_digit() || c == '.') && !trimmed.is_empty() {
        format!("java.math.BigDecimal.valueOf({})", java_int_lit(trimmed))
    } else {
        if trimmed.contains("BigDecimal") {
            trimmed.to_string()
        } else if resolve_var_java_type(trimmed, proc).is_some_and(|t| t.contains("String")) {
            // Declared-String operand: BigDecimal.valueOf has no String
            // overload — the String constructor is the numeric-text parse.
            format!("new java.math.BigDecimal(String.valueOf({}))", trimmed)
        } else {
            format!("java.math.BigDecimal.valueOf({})", java_int_lit(trimmed))
        }
    }
}

/// to_char(sysdate, f) rendered as `SimpleDateFormat(f).format(<date>)` is a String;
/// when the context needs a Timestamp, the whole expression is equivalent to
/// `<date>` itself (date arg) or must be re-parsed (string arg).
pub(crate) fn simplify_ts_expr(expr: &str) -> Option<String> {
    let mut s = expr.trim().to_string();
    if s.starts_with("((java.sql.Timestamp)") && s.ends_with(')') {
        let inner = &s["((java.sql.Timestamp)".len()..s.len() - 1];
        if inner.contains("SimpleDateFormat") {
            s = inner.trim().to_string();
        }
    }
    if !s.starts_with("new java.text.SimpleDateFormat(") {
        return None;
    }
    let pos = s.find(").format(")?;
    let after = &s[pos + ").format(".len()..];
    let arg = after.strip_suffix(')').unwrap_or(after).trim().to_string();
    if arg.is_empty() {
        return None;
    }
    let arg_is_date = arg.starts_with("new java.sql.Timestamp")
        || arg.starts_with("java.sql.Timestamp")
        || arg.starts_with("new java.util.Date")
        || arg.starts_with("java.sql.Date");
    if arg_is_date {
        Some(arg)
    } else {
        Some(format!("java.sql.Timestamp.valueOf(String.valueOf({}))", arg))
    }
}

fn is_string_var(expr_str: &str, proc: &ProcedureInfo) -> bool {
    let name = expr_str.trim();
    let base = name.split(['.', '(']).next().unwrap_or(name);
    if let Some(ty) = proc.local_vars.get(&base.to_lowercase()) {
        return ty == "String";
    }
    let base_lower = base.to_lowercase().replace("_", "");
    for (var_name, var_type) in &proc.local_vars {
        let var_lower = var_name.to_lowercase().replace("_", "");
        if var_lower == base_lower {
            return var_type == "String";
        }
    }
    for p in &proc.parameters {
        let p_lower = p.name.to_lowercase().replace("_", "");
        if p_lower == base_lower || crate::naming::snake_to_camel(&p.name) == base {
            return p.java_type == "String";
        }
    }
    false
}

fn looks_string_expr(s: &str, proc: &ProcedureInfo) -> bool {
    let t = s.trim();
    if t.starts_with("Double.parseDouble")
        || t.starts_with("Long.parseLong")
        || t.starts_with("Integer.parseInt")
        || t.starts_with("Float.parseFloat")
        || t.starts_with("Math.")
        || t.starts_with("((Number)")
        || t.starts_with("java.math.BigDecimal")
        || t.starts_with("(double)")
        || t.starts_with("(int)")
        || t.starts_with("(long)")
        || t.ends_with(".length()")
        || t.ends_with(".intValue()")
        || t.ends_with(".longValue()")
        || t.ends_with(".doubleValue()")
        || t.contains(".indexOf(")
        || t.contains(".charAt(")
    {
        return false;
    }
    t.contains(".substring(") || t.contains(".concat(") || t.starts_with('"') || is_string_var(t, proc)
}

fn looks_bd_expr(s: &str) -> bool {
    let t = s.trim();
    if t.starts_with("Math.") || t.starts_with("Double.parseDouble") || t.starts_with("Long.parseLong") {
        return false;
    }
    t.contains("BigDecimal")
        || t.contains(".multiply(")
        || t.contains(".subtract(")
        || t.contains(".add(")
        || t.contains(".divide(")
        || t.contains(".setScale(")
        || t.contains(".abs(")
        || t.contains(".negate(")
}

/// Root cause B3 (#107 follow-up): if `expr_str` is *entirely* a single call to a
/// known cross-package service method (`<svcVar>.<method>(...)`), return that
/// method's declared Java return type. `looks_bd_expr`/`is_bigdecimal_var` only
/// recognize BigDecimal via textual markers on the call site itself (`.multiply(`,
/// a literal `"BigDecimal"`, a known local/param type) — a call expression like
/// `fooService.barFn(x)` carries none of those, even when `barFn`'s registered
/// return type is BigDecimal. Same-package `this.method(...)` calls are not
/// resolved here: `package_proc_params` (unlike `all_proc_params`) does not carry
/// return types, and adding it is out of scope for this fix.
fn call_expr_return_type(expr_str: &str, proc: &ProcedureInfo) -> Option<String> {
    let t = expr_str.trim();
    let paren_pos = t.find('(')?;
    if !t.ends_with(')') {
        return None;
    }
    // Confirm the parens starting at `paren_pos` are balanced and close exactly at
    // the end of `t` — rejects chained calls like `svc.foo(x).bar()`, where the
    // return type of the outer `.bar()` call (not `foo`) would be the one that
    // matters, and this function has no way to resolve that.
    let mut depth = 0i32;
    let mut closes_at_end = false;
    for (i, c) in t.char_indices().skip(paren_pos) {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    closes_at_end = i == t.len() - 1;
                    break;
                }
            }
            _ => {}
        }
    }
    if !closes_at_end {
        return None;
    }
    let head = &t[..paren_pos];
    let dot_pos = head.rfind('.')?;
    let svc_var = &head[..dot_pos];
    let method = &head[dot_pos + 1..];
    if svc_var.is_empty() || method.is_empty() {
        return None;
    }
    // Issue #136-A: same-package self-calls emit `this.<fn>(...)` — resolve
    // the return type from the sibling-return table (all overloads must
    // agree, mirroring the cross-package rule below).
    if svc_var == "this" {
        let rets = proc.package_proc_returns.get(method)?;
        let first = rets.first()?.clone()?;
        return if rets.iter().all(|r| r.as_deref() == Some(first.as_str())) { Some(first) } else { None };
    }
    let candidates = proc.all_proc_params.get(method)?;
    let matches: Vec<&GlobalFnEntry> = candidates.iter().filter(|e| e.svc_var == svc_var).collect();
    let first = matches.first()?.return_type.clone()?;
    if matches.iter().all(|e| e.return_type.as_deref() == Some(first.as_str())) {
        Some(first)
    } else {
        None
    }
}

/// Normalize a package/var name for cross-registry comparison: lowercase
/// with underscores stripped (matches `pkgInstCrossdayDeal` ↔
/// `pkg_inst_crossday_deal`).
fn norm_name_key(s: &str) -> String {
    s.to_lowercase().replace('_', "")
}

/// `other_pkg.var` → `<pkg>Service.<var>` when `other_pkg` is a known
/// package (proc_summaries snapshot in `cross_pkg_vars`) and `var` is one
/// of its package-level variables. Returns None otherwise — caller falls
/// back to TOBEFIX.
fn cross_pkg_var_access(proc: &ProcedureInfo, pkg_ref: &str, field: &str) -> Option<String> {
    cross_pkg_var_info(proc, pkg_ref, field).map(|(access, _)| access)
}

/// Lookup variant returning the emitted access plus the target VarInfo —
/// assignment lowering needs `is_constant` to refuse writes to `final`
/// package vars (issue #136 corpus).
fn cross_pkg_var_info<'a>(
    proc: &'a ProcedureInfo,
    pkg_ref: &str,
    field: &str,
) -> Option<(String, &'a crate::types::VarInfo)> {
    let pkg_key = norm_name_key(pkg_ref);
    let (svc_var, vars) = proc.cross_pkg_vars.iter().find(|(k, _)| norm_name_key(k) == pkg_key).map(|(_, v)| v)?;
    let field_key = norm_name_key(field);
    let (var_name, var_info) = vars
        .iter()
        .find(|(k, _)| norm_name_key(k) == field_key)
        .or_else(|| vars.iter().find(|(k, _)| k.eq_ignore_ascii_case(field)))?;
    Some((pkg_var_access(proc, svc_var, var_name), var_info))
}

/// `<svc>.<var>` 包变量访问；svc 即本过程所属服务时降级为 `this.<var>`
/// （合并模型下自包限定名 `pkg.var` 不应发出不存在的服务字段——
/// `rptAddedFunctionService.outErrMsg` 在 RptAddedFunctionService 内部
/// 无此实例字段，javac 报类型错误）。
fn pkg_var_access(proc: &ProcedureInfo, svc_var: &str, var_name: &str) -> String {
    let own_svc = {
        let cn = crate::naming::package_to_classname(&proc.package);
        let mut c = cn.chars();
        let base = match c.next() {
            Some(f) => f.to_ascii_lowercase().to_string() + c.as_str(),
            None => String::new(),
        };
        format!("{}Service", base)
    };
    let field = snake_to_camel(var_name);
    if svc_var == own_svc {
        format!("this.{}", field)
    } else {
        format!("{}.{}", svc_var, field)
    }
}

/// Bare-name variant: identifier IS a known package name and that package
/// has a package variable of the same name (`pkg_inst_crossday_deal`
/// shape) → `<pkg>Service.<var>`.
fn cross_pkg_self_var_access(proc: &ProcedureInfo, name: &str) -> Option<String> {
    let key = norm_name_key(name);
    let (svc_var, vars) = proc.cross_pkg_vars.iter().find(|(k, _)| norm_name_key(k) == key).map(|(_, v)| v)?;
    let var_name =
        vars.keys().find(|k| norm_name_key(k) == key).or_else(|| vars.keys().find(|k| k.eq_ignore_ascii_case(name)))?;
    Some(pkg_var_access(proc, svc_var, var_name))
}

/// Java type of `base_var.field` for record-typed variables/parameters
/// (%ROWTYPE locals, record params, composite_type_shims fields). Checks
/// locals first, then OUT/IN parameters.
pub(crate) fn record_field_java_type(proc: &ProcedureInfo, base_var: &str, field: &str) -> Option<String> {
    let bl = base_var.to_lowercase();
    proc.rowtype_field_types
        .get(&bl)
        .or_else(|| proc.param_rowtype_fields.get(&bl))
        .and_then(|ft| ft.get(&field.to_lowercase()).cloned())
}

/// True when `expr` is a `base.field` reference whose record field type is a
/// `java.util.List` (composite_type_shims parallel-list field).
fn record_list_field_access(expr: &ogsql_parser::ast::Expr, proc: &ProcedureInfo) -> bool {
    let (base, field) = match expr {
        ogsql_parser::ast::Expr::FieldAccess { object, field } => {
            let base = match object.as_ref() {
                ogsql_parser::ast::Expr::PlVariable(n) | ogsql_parser::ast::Expr::ColumnRef(n) => n.join("."),
                _ => return false,
            };
            (base, field.clone())
        }
        ogsql_parser::ast::Expr::PlVariable(n) | ogsql_parser::ast::Expr::ColumnRef(n) => {
            let joined = n.join(".");
            match joined.rsplit_once('.') {
                Some((b, f)) => (b.to_string(), f.to_string()),
                None => return false,
            }
        }
        _ => return false,
    };
    record_field_java_type(proc, &base, &field).map(|t| t.contains("List<")).unwrap_or(false)
}

/// `base.field` reference check used by the parallel-list append lowering.
fn expr_is_field_ref(expr: &ogsql_parser::ast::Expr, base: &str, field: &str) -> bool {
    record_list_field_ref(expr).map(|(b, f)| b.eq_ignore_ascii_case(base) && f.eq_ignore_ascii_case(field))
        == Some(true)
}

fn record_list_field_ref(expr: &ogsql_parser::ast::Expr) -> Option<(String, String)> {
    match expr {
        ogsql_parser::ast::Expr::FieldAccess { object, field } => {
            let base = match object.as_ref() {
                ogsql_parser::ast::Expr::PlVariable(n) | ogsql_parser::ast::Expr::ColumnRef(n) => n.join("."),
                _ => return None,
            };
            Some((base, field.clone()))
        }
        ogsql_parser::ast::Expr::PlVariable(n) | ogsql_parser::ast::Expr::ColumnRef(n) => {
            let joined = n.join(".");
            joined.rsplit_once('.').map(|(b, f)| (b.to_string(), f.to_string()))
        }
        _ => None,
    }
}

/// Flatten a left-associative `a || b || c` concat chain into operands.
fn flatten_concat<'a>(expr: &'a ogsql_parser::ast::Expr, out: &mut Vec<&'a ogsql_parser::ast::Expr>) {
    if let ogsql_parser::ast::Expr::BinaryOp { left, op, right } = expr {
        if op == "||" {
            flatten_concat(left, out);
            flatten_concat(right, out);
            return;
        }
    }
    out.push(expr);
}

/// Map-typed Java expression for a record/composite variable or OUT param
/// (`m` → `m`, OUT `m` → `(Map) m.get()`, Object-typed → cast).
fn composite_map_expr(base: &str, proc: &ProcedureInfo) -> String {
    let camel = snake_to_camel(base);
    if is_out_param(base, proc) {
        return format!("((java.util.Map<String, Object>) {}.get())", camel);
    }
    let base_type = proc.local_vars.get(&base.to_lowercase()).map(|s| s.as_str()).unwrap_or("");
    if base_type == "Object" || base_type.is_empty() {
        format!("((java.util.Map<String, Object>) {})", camel)
    } else {
        camel
    }
}

/// True for the SQL empty-array literal `'{}'`, including a `::type[]` cast.
fn is_empty_array_literal(expr: &ogsql_parser::ast::Expr) -> bool {
    use ogsql_parser::ast::{Expr, Literal};
    match expr {
        Expr::Literal(Literal::String(s)) => s.trim() == "{}",
        Expr::TypeCast { expr, .. } => is_empty_array_literal(expr),
        _ => false,
    }
}

/// Assignment to a `java.util.List` record field of a composite_type_shims
/// type. `'{}'` (empty array literal, possibly cast) re-seats an empty list;
/// `field || e1 || e2 …` appends each element to the parallel list (SQL array
/// `||` is append — appending `'{}'` adds zero elements, a no-op); anything
/// else falls back to a typed `put`.
fn composite_list_assign(
    base: &str,
    field: &str,
    list_ty: &str,
    value: &ogsql_parser::ast::Expr,
    proc: &ProcedureInfo,
) -> String {
    let map_expr = composite_map_expr(base, proc);
    let field_key = snake_to_camel(field);
    let mut ops: Vec<&ogsql_parser::ast::Expr> = Vec::new();
    flatten_concat(value, &mut ops);
    if ops.len() == 1 && is_empty_array_literal(ops[0]) {
        return format!("{}.put(\"{}\", new {}());", map_expr, field_key, list_arraylist_type(list_ty));
    }
    if ops.len() >= 2 && expr_is_field_ref(ops[0], base, field) {
        let arr_ty = list_arraylist_type(list_ty);
        let adds: Vec<String> = ops[1..]
            .iter()
            .filter(|op| !is_empty_array_literal(op))
            .map(|op| {
                let elem = expr_to_java(op, proc);
                format!(
                    "(({}) {}.computeIfAbsent(\"{}\", _k -> new {}())).add({});",
                    list_ty, map_expr, field_key, arr_ty, elem
                )
            })
            .collect();
        if adds.is_empty() {
            return "// no-op: append of empty array literal".to_string();
        }
        return adds.join(" ");
    }
    let val_java = expr_to_java(value, proc);
    format!("{}.put(\"{}\", {});", map_expr, field_key, val_java)
}

/// `java.util.List<X>` → `java.util.ArrayList<X>` initializer type.
fn list_arraylist_type(list_ty: &str) -> String {
    if let Some(inner) = list_ty
        .strip_prefix("java.util.List<")
        .or_else(|| list_ty.strip_prefix("List<"))
        .and_then(|s| s.strip_suffix('>'))
    {
        format!("java.util.ArrayList<{}>", inner)
    } else {
        "java.util.ArrayList<Object>".into()
    }
}

pub(crate) fn typed_rowtype_field(raw_get: String, base_var: &str, field: &str, proc: &ProcedureInfo) -> String {
    let field_type = match record_field_java_type(proc, base_var, field) {
        Some(t) => t,
        None => return raw_get,
    };
    let field_type = field_type.as_str();
    if field_type.contains("List<") {
        // composite_type_shims parallel-list field: the map slot holds a
        // java.util.List — cast the raw Object get so callers get a typed
        // List (indexOf/subscript/size compile).
        return format!("(({}) {})", field_type, raw_get);
    }
    if field_type.contains("Timestamp") {
        // Cast of null is null — no NPE, and the arithmetic timestamp-branch
        // recognizes the ((java.sql.Timestamp) ...) prefix.
        format!("((java.sql.Timestamp) {})", raw_get)
    } else if field_type == "Long" || field_type == "long" {
        format!("({} == null ? null : ((Number) {}).longValue())", raw_get, raw_get)
    } else if field_type == "Integer" || field_type == "int" {
        format!("({} == null ? null : ((Number) {}).intValue())", raw_get, raw_get)
    } else if field_type == "Double" || field_type == "double" {
        format!("({} == null ? null : ((Number) {}).doubleValue())", raw_get, raw_get)
    } else if field_type == "Float" || field_type == "float" {
        format!("({} == null ? null : ((Number) {}).floatValue())", raw_get, raw_get)
    } else if field_type.contains("BigDecimal") {
        format!("({} == null ? null : new java.math.BigDecimal(String.valueOf({})))", raw_get, raw_get)
    } else if field_type == "Boolean" || field_type == "boolean" {
        format!("((Boolean) {})", raw_get)
    } else if field_type == "String" {
        format!("((String) {})", raw_get)
    } else if field_type.contains("java.sql.Date") || field_type == "Date" {
        format!("((java.sql.Date) {})", raw_get)
    } else if field_type.contains("Map<") || field_type.contains("java.util.Map") {
        format!("((java.util.Map<String, Object>) {})", raw_get)
    } else {
        raw_get
    }
}

fn is_temporal_java_expr(t: &str, proc: &ProcedureInfo) -> bool {
    looks_like_timestamp_expr(t, proc)
        || is_timestamp_or_date_var(t, proc)
        || t.contains("((java.sql.Timestamp)")
        || t.contains("java.sql.Timestamp.valueOf(")
        || t.contains("java.sql.Date.valueOf(")
        || t.contains(".toLocalDateTime()")
}

fn temporal_to_local_date(t: &str) -> String {
    format!("new java.sql.Date(({}).getTime()).toLocalDate()", t)
}

/// Render `arg` as a `java.time.LocalDate` expression.
///
/// Timestamp/Date-typed arguments must NOT round-trip through
/// `Timestamp.toString()` + `LocalDate.parse`: `toString()` yields
/// `yyyy-MM-dd HH:mm:ss.SSS`, which matches no date-only
/// `DateTimeFormatter` pattern and threw DateTimeParseException on every
/// call (issue #128). Temporal args convert via epoch millis instead.
fn local_date_arg(arg: &str, proc: &ProcedureInfo) -> String {
    let t = arg.trim();
    if is_temporal_java_expr(t, proc) {
        temporal_to_local_date(t)
    } else {
        // `_parseLocalDate` (service helper): bare LocalDate.parse throws
        // DateTimeParseException on mock/test values like "1"/"test_x" or
        // datetime strings — the helper trims, splits the time part, tries
        // ISO then [yyyy-MM-dd][yyyyMMdd], and falls back to 2024-01-01.
        format!("_parseLocalDate(String.valueOf({}), null)", t)
    }
}

/// `local_date_arg` variant that keeps the `DateTimeFormatter` pattern for
/// string arguments (TO_DATE with an explicit format).
fn local_date_arg_fmt(arg: &str, fmt_pattern: &str, proc: &ProcedureInfo) -> String {
    let t = arg.trim();
    if is_temporal_java_expr(t, proc) {
        temporal_to_local_date(t)
    } else {
        format!("_parseLocalDate(String.valueOf({}), \"{}\")", t, fmt_pattern)
    }
}

fn is_timestamp_or_date_var(expr_str: &str, proc: &ProcedureInfo) -> bool {
    let name = expr_str.trim();
    let base = name.split(['.', '(']).next().unwrap_or(name);
    if let Some(ty) = proc.local_vars.get(&base.to_lowercase()) {
        return ty.contains("Timestamp") || ty.contains("java.sql.Date") || ty == "Date";
    }
    let base_lower = base.to_lowercase().replace("_", "");
    for (var_name, var_type) in &proc.local_vars {
        let var_lower = var_name.to_lowercase().replace("_", "");
        if var_lower == base_lower {
            return var_type.contains("Timestamp") || var_type.contains("java.sql.Date") || var_type == "Date";
        }
    }
    for p in &proc.parameters {
        let p_lower = p.name.to_lowercase().replace("_", "");
        if p_lower == base_lower || crate::naming::snake_to_camel(&p.name) == base {
            return p.java_type.contains("Timestamp") || p.java_type.contains("java.sql.Date") || p.java_type == "Date";
        }
    }
    if name.contains("new java.sql.Timestamp")
        && !name.contains(" - ")
        && !name.contains(" + ")
        && !name.contains(" / ")
        && !name.contains(" * ")
    {
        return true;
    }
    if name == "new java.sql.Timestamp(System.currentTimeMillis())"
        || (name.contains("System.currentTimeMillis()")
            && !name.contains(" - ")
            && !name.contains(" + ")
            && !name.contains(".getYear()")
            && !name.contains(".getMonthValue()")
            && !name.contains(".getDayOfMonth()"))
    {
        return true;
    }
    if name.contains("new java.sql.Date")
        && !name.contains(" - ")
        && !name.contains(" + ")
        && !name.contains(".getYear()")
        && !name.contains(".getMonthValue()")
        && !name.contains(".getDayOfMonth()")
    {
        return true;
    }
    false
}

fn needs_get_unwrap(expr: &str) -> bool {
    (expr.contains(".get(") || expr.contains(".getOrDefault("))
        && !expr.contains(".longValue()")
        && !expr.contains("::longValue")
        && !expr.contains(".intValue()")
        && !expr.contains(".doubleValue()")
        && !expr.contains(".floatValue()")
}

/// Generate null-safe Number extraction from Map .get() or .getOrDefault() result
fn safe_long_value(expr: &str) -> String {
    // String-producing operands (`SimpleDateFormat.format`, concat chains)
    // cannot cast to Number — parse the text inside the same null-safe
    // Optional wrapper so SQL NULL still degrades to 0L.
    if expr.contains(".format(") || expr.contains(".concat(") || expr.contains("(String)") {
        return format!(
            "java.util.Optional.ofNullable({}).map(__o -> Long.parseLong(String.valueOf(__o))).orElse(0L)",
            expr
        );
    }
    // Parenthesize the operand: `(Number) a + 1` parses as `((Number) a) + 1`
    // (Number + int is a compile error); the cast must cover the whole expr.
    format!("java.util.Optional.ofNullable((Number) ({})).map(Number::longValue).orElse(0L)", expr)
}

/// Coerce a numeric-range FOR bound to the loop counter's Java type
/// (issue #136-E). Record/Map field reads (`.get`/`.getOrDefault`) yield
/// `Object`, which cannot appear in `counter <= bound` — route them through
/// the null-safe long extraction. A boxed `Long` counter also rejects a
/// bare int literal in `for (v = 1; ...)`, so suffix `L`.
pub(crate) fn coerce_range_for_bound(bound: &str, counter_java_type: &str) -> String {
    let b = bound.trim();
    let b = if needs_get_unwrap(b) { safe_long_value(b) } else { b.to_string() };
    // Issue #153: the generic-<T> unresolved-fn stub cannot be an operand of
    // `counter <= bound` — route through String so any expr shape compiles
    // (the stub throws during evaluation anyway).
    if b.contains("fluxgaussUnresolvedFn(") {
        return format!("Integer.parseInt(String.valueOf({}))", b);
    }
    if counter_java_type == "Long" {
        if let Some(digits) = int_literal_digits(&b) {
            return format!("{}L", digits);
        }
    }
    b
}

/// Unwrap an `Optional...orElse(null)` operand produced by array_position /
/// array_length into `Optional.map(<fn>).orElse(<default>)`. `map_fn` is a
/// method reference/lambda body applied to the boxed element; `default` is
/// the Java literal for the empty case (`null` preserves SQL NULL, `0L`
/// matches the arithmetic convention).
fn optional_unwrap(expr: &str, map_fn: &str, default: &str) -> Option<String> {
    let t = expr.trim();
    const SUFFIX: &str = ".orElse(null)";
    if t.starts_with("java.util.Optional") && t.ends_with(SUFFIX) {
        Some(format!("{}.map({}).orElse({})", &t[..t.len() - SUFFIX.len()], map_fn, default))
    } else {
        None
    }
}

/// An operand that already lowers to `java.util.Optional...orElse(null)`
/// (array_position / array_length) cannot be cast to Number or concatenated
/// into arithmetic — unwrap it to a primitive long with the same NULL->0
/// convention as `safe_long_value`. SQL NULL in arithmetic is an error; the
/// generated code cannot raise it, so the delivery-aligned default is 0.
fn optional_numeric_operand(expr: &str) -> Option<String> {
    optional_unwrap(expr, "Number::longValue", "0L")
}

/// Extract (value_java, unit) from an interval expression (literal or concat).
/// Unit is normalized to month/year/day/hour — the caller converts to Java.
fn interval_count_unit(expr: &ogsql_parser::ast::Expr, proc: &ProcedureInfo) -> Option<(String, String)> {
    use ogsql_parser::ast::{DataType, Expr};
    let inner = match expr {
        Expr::TypeCast { expr, type_name: DataType::Interval(_), .. } => expr.as_ref(),
        _ => return None,
    };
    interval_count_unit_inner(inner, proc)
}

/// Like `interval_count_unit` but takes the already-unwrapped interval body.
fn interval_count_unit_inner(inner: &ogsql_parser::ast::Expr, proc: &ProcedureInfo) -> Option<(String, String)> {
    use ogsql_parser::ast::{Expr, Literal};
    let inner = match inner {
        Expr::Parenthesized(p) => p.as_ref(),
        other => other,
    };
    let (value, unit) = match inner {
        Expr::Literal(Literal::String(value)) => {
            let mut parts = value.split_whitespace();
            (parts.next()?.to_string(), parts.next()?.to_ascii_lowercase())
        }
        Expr::BinaryOp { left, op, right } if op == "||" => {
            let unit = match right.as_ref() {
                Expr::Literal(Literal::String(value)) => value.trim().to_ascii_lowercase(),
                _ => return None,
            };
            (expr_to_java(left, proc), unit)
        }
        _ => return None,
    };
    let unit = if unit.starts_with("month") {
        "month"
    } else if unit.starts_with("year") {
        "year"
    } else if unit.starts_with("day") {
        "day"
    } else if unit.starts_with("hour") {
        "hour"
    } else {
        return None;
    };
    Some((value, unit.to_string()))
}

/// Deref a rendered value expression if it is a bare promoted local var
/// (AtomicReference holder for an OUT arg) — the bare name is the reference,
/// not the value. Call-argument OUT positions are handled separately
/// (emit_cross_pkg_call passes the AtomicReference itself), so callers use
/// this only for value contexts: arithmetic/comparison operands, assignment
/// RHS, IF/WHILE conditions, RETURN expressions. (M5, #114 review)
pub(crate) fn maybe_deref_promoted(e: &str, proc: &ProcedureInfo) -> String {
    let t = e.trim();
    if is_bare_identifier(t) {
        let is_promoted =
            proc.out_local_vars.keys().any(|k| crate::naming::snake_to_camel(k) == t) || has_pending_out_promotion(t);
        if is_promoted {
            return format!("{}.get()", t);
        }
    }
    t.to_string()
}

/// True for operand strings that are cheap to null-check: a bare or dotted
/// identifier (`vX`, `this.vX`, `pkg.CONST`) with no calls/operators, so
/// emitting `operand == null` neither duplicates side effects nor hits
/// precedence pitfalls. Literals, `null`, and complex expressions return
/// false (complex nullable operands remain a documented residual — they
/// already NPE'd before issue #192 made NULL reachable).
fn is_simple_nullable_ref(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '$')
        && !t.chars().next().is_some_and(|c| c.is_ascii_digit())
}

/// JDK methods that are pure (no side effects, deterministic) — safe to
/// duplicate into a null guard. `this.*` calls are always treated as
/// effectful regardless of name (PL functions may mutate state).
const PURE_GUARD_METHODS: &[&str] = &[
    "add",
    "subtract",
    "multiply",
    "divide",
    "negate",
    "abs",
    "setScale",
    "compareTo",
    "signum",
    "valueOf",
    "equals",
    "compareToIgnoreCase",
    "longValue",
    "intValue",
    "doubleValue",
    "floatValue",
    "shortValue",
    "byteValue",
    "booleanValue",
    "toString",
    "trim",
    "strip",
    "isEmpty",
    "length",
    "size",
    "charAt",
    "codePointAt",
    "startsWith",
    "endsWith",
    "contains",
    "substring",
    "replace",
    "replaceAll",
    "concat",
    "matches",
    "get",
    "getOrDefault",
    "hashCode",
    "ordinal",
    "getTime",
    "toLocalDate",
    "toLocalDateTime",
    "format",
    "parseLong",
    "parseInt",
    "parseDouble",
    "parseFloat",
    "valueOf",
    "copyOf",
    "asList",
    "requireNonNullElse",
    "requireNonNull",
    "isNull",
    "nonNull",
    "max",
    "min",
    // Math.* — deterministic, no side effects.
    "floor",
    "ceil",
    "round",
    "rint",
    "sqrt",
    "cbrt",
    "pow",
    "exp",
    "log",
    "log10",
    "log1p",
    "sin",
    "cos",
    "tan",
    "asin",
    "acos",
    "atan",
    "atan2",
    "sinh",
    "cosh",
    "tanh",
    "IEEEremainder",
    "hypot",
    "copySign",
    "scalb",
    "ulp",
    "nextUp",
    "nextDown",
    "toDegrees",
    "toRadians",
    "floorDiv",
    "floorMod",
    "addExact",
    "subtractExact",
    "multiplyExact",
    "incrementExact",
    "decrementExact",
    "negateExact",
    "toIntExact",
    // `new java.math.BigDecimal(...)` — allocation is side-effect free.
    "BigDecimal",
];

/// Name of the outermost depth-0 call in `s` (the last `name(` whose `(`
/// sits at bracket depth 0), plus whether it is a `Math.*` call. Used to
/// tell `BigDecimal`-producing chains (`(x).subtract(y)`, `a.add(b)`) from
/// primitive-double producers (`Math.floor(..)`, `(Math.pow(..)) + 1`).
fn outermost_call_name(s: &str) -> Option<(String, bool)> {
    let b = s.as_bytes();
    let mut depth = 0i32;
    let mut result = None;
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                let q = b[i];
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                    } else if b[i] == q {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'(' | b'[' | b'{' => {
                if depth == 0 {
                    // Walk back over whitespace to the identifier before `(`.
                    let mut j = i;
                    while j > 0 && b[j - 1].is_ascii_whitespace() {
                        j -= 1;
                    }
                    if j > 0 && (b[j - 1].is_ascii_alphanumeric() || b[j - 1] == b'_') {
                        let end = j - 1;
                        let mut start = end;
                        while start > 0 && (b[start - 1].is_ascii_alphanumeric() || b[start - 1] == b'_') {
                            start -= 1;
                        }
                        if let Some(name) = s.get(start..=end) {
                            let before = s.get(..start).unwrap_or("").trim_end();
                            result = Some((name.to_string(), before.ends_with("Math.")));
                        }
                    }
                }
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    result
}

/// BigDecimal instance/static methods whose result is already
/// `java.math.BigDecimal` — wrapping such an expression in
/// `BigDecimal.valueOf(...)` does not compile (no boxed overload).
fn outermost_is_bigdecimal_call(s: &str) -> bool {
    // See through fully-wrapping parens: `((x ? null : y).subtract(z))`
    // keeps `.subtract(` at depth >= 1 otherwise and the producer check
    // misses it, letting `BigDecimal.valueOf(BigDecimal)` slip through.
    let s = strip_outer_parens_all(s);
    const BD_METHODS: &[&str] = &[
        "add",
        "subtract",
        "multiply",
        "divide",
        "negate",
        "abs",
        "setScale",
        "remainder",
        "pow",
        "max",
        "min",
        "stripTrailingZeros",
        "scaleByPowerOfTen",
        "movePointLeft",
        "movePointRight",
        "ulp",
        "BigDecimal",
    ];
    outermost_call_name(s).is_some_and(|(name, is_math)| !is_math && BD_METHODS.contains(&name.as_str()))
}

/// True when `s` contains an effectful call (`this.fn()`, mapper/query
/// calls, unknown methods) — operands with calls must not be duplicated
/// into a null guard. Pure JDK methods (BigDecimal arithmetic, String
/// ops, unboxing) are exempt since re-evaluation is side-effect free.
fn java_expr_has_call(s: &str) -> bool {
    let b = s.as_bytes();
    for i in 1..b.len() {
        if b[i] != b'(' {
            continue;
        }
        // Walk back over whitespace to the identifier before `(`.
        let mut j = i;
        while j > 0 && b[j - 1].is_ascii_whitespace() {
            j -= 1;
        }
        if j == 0 || !(b[j - 1].is_ascii_alphanumeric() || b[j - 1] == b'_') {
            continue; // grouping paren, not a call
        }
        let end = j - 1;
        let mut start = end;
        while start > 0 && (b[start - 1].is_ascii_alphanumeric() || b[start - 1] == b'_') {
            start -= 1;
        }
        let Some(name) = s.get(start..=end) else { continue };
        // `this.name(` is always a PL/generated call — effectful.
        let before = s.get(..start).unwrap_or("").trim_end();
        if before.ends_with("this.") {
            return true;
        }
        if !PURE_GUARD_METHODS.contains(&name) {
            return true;
        }
    }
    false
}

/// Guard clauses `(operand == null)` for every operand that can actually
/// hold SQL NULL: simple refs plus NULL-yielding ternaries (our
/// null-propagating arithmetic/comparison forms) that contain no calls.
/// Returns an empty vec when nothing needs guarding.
fn null_guard_clauses(operands: &[&str], proc: &ProcedureInfo) -> Vec<String> {
    operands
        .iter()
        .filter_map(|s| {
            let t = strip_outer_parens_all(s.trim());
            // `is_primitive_emitted_param`: IN params declared boxed may
            // still be emitted as Java primitives (`int pN`) — `pN == null`
            // would not compile, and they can never hold NULL anyway.
            if t.is_empty()
                || is_nullish_java_expr(t)
                || expr_never_null_java(t, proc)
                || is_primitive_emitted_param(t, proc)
            {
                return None;
            }
            if is_simple_nullable_ref(t) {
                return Some(format!("java.util.Objects.isNull({})", t));
            }
            // `(a == null ? null : (a + b))`-style operands re-evaluate
            // pure, so a guard is safe. `Objects.isNull` is used instead of
            // `== null` because the ternary can yield a primitive (`null`
            // boxes with `int`/`boolean` branches) — `isNull` autoboxes and
            // is legal on every operand shape.
            if has_top_level_question(t) && !java_expr_has_call(t) {
                return Some(format!("java.util.Objects.isNull({})", t));
            }
            None
        })
        .collect()
}

/// Issue #192 round 2: NULL-propagating arithmetic. When any operand can
/// hold NULL the whole expression must yield NULL (SQL three-valued logic),
/// not the type zero — `(a == null || b == null) ? null : (a + b)`.
/// Operands are checked on their *original* Java strings so the guard also
/// covers values that become null inside wrappers like `BigDecimal.valueOf`.
fn null_propagating_arith(operands: &[&str], inner: &str, proc: &ProcedureInfo) -> String {
    let guards = null_guard_clauses(operands, proc);
    if guards.is_empty() {
        return inner.to_string();
    }
    // Fully parenthesised: the result is a top-level ternary and must stay
    // atomic when embedded as an operand of an outer expression.
    format!("(({}) ? null : ({}))", guards.join(" || "), inner)
}

/// True when a Java boolean-valued expression can evaluate to `null`
/// (boxed `Boolean` var, our `(guard) ? (Boolean) null : ...` comparison
/// form, or an unresolved call) and therefore must not be unboxed by `if`,
/// `!`, `&&`, `||`. Primitive-producing forms (comparisons, `&&`/`||`,
/// `!`, `.equals`, `compareTo(...) <op> 0`) return false.
fn java_condition_may_be_null(s: &str, proc: &ProcedureInfo) -> bool {
    let t = strip_outer_parens_all(s.trim());
    if t.is_empty() || t == "true" || t == "false" {
        return false;
    }
    if t.starts_with("Boolean.TRUE.equals(") || t.starts_with("Boolean.FALSE.equals(") {
        return false;
    }
    // A top-level ternary may yield the `(Boolean) null` branch.
    if has_top_level_question(t) {
        return true;
    }
    // `_and3`/`_or3`/`_not3` always return a nullable `Boolean` — check
    // before the operator contains-probes below, which would misfire on
    // `==`/`&&` inside the helper's arguments (issue #192 round 3).
    if t.starts_with("_and3(") || t.starts_with("_or3(") || t.starts_with("_not3(") {
        return true;
    }
    if t.contains("&&")
        || t.contains("||")
        || t.contains("==")
        || t.contains("!=")
        || t.contains(">=")
        || t.contains("<=")
        || t.contains(" > ")
        || t.contains(" < ")
        || t.contains(".equals(")
        || t.contains("compareTo(")
        || t.starts_with('!')
    {
        return false;
    }
    // Primitive-emitted IN params (`boolean pX`) can never be null even
    // though their declared java_type is boxed.
    if is_primitive_emitted_param(t, proc) {
        return false;
    }
    !expr_never_null_java(t, proc)
}

/// True when a generated Java expression can evaluate to `null` — used to
/// guard unboxing sites such as CASE-selector equality (issue #192).
pub(crate) fn expr_may_be_null_java(s: &str, proc: &ProcedureInfo) -> bool {
    let t = strip_outer_parens_all(s.trim());
    // Call-containing exprs are excluded: callers duplicate the string
    // into a guard, and re-invoking `this.fn()`/mapper calls would double
    // side effects.
    !t.is_empty() && !java_expr_has_call(t) && !is_primitive_emitted_param(t, proc) && !expr_never_null_java(t, proc)
}

/// Post-pass for comparison operators: when either operand can hold SQL
/// NULL, ordering/equality vs NULL is UNKNOWN — emit a null-propagating
/// `Boolean` (`(a == null || b == null) ? (Boolean) null : Boolean.valueOf(...)`)
/// so value contexts keep 3VL and condition contexts can fold NULL→false
/// via `Boolean.TRUE.equals` in `bool_expr_to_java`.
fn comparison_null_guard(
    result: &str,
    left: &ogsql_parser::ast::Expr,
    right: &ogsql_parser::ast::Expr,
    proc: &ProcedureInfo,
) -> String {
    let trimmed = result.trim();
    if trimmed == "true" || trimmed == "false" || trimmed.starts_with("/*") {
        return result.to_string();
    }
    let l = maybe_deref_promoted(&expr_to_java(left, proc), proc);
    let r = maybe_deref_promoted(&expr_to_java(right, proc), proc);
    if is_nullish_java_expr(strip_outer_parens_all(l.trim())) || is_nullish_java_expr(strip_outer_parens_all(r.trim()))
    {
        // `x = NULL` already folded to a constant — never re-wrap.
        return result.to_string();
    }
    let guards = null_guard_clauses(&[l.as_str(), r.as_str()], proc);
    if guards.is_empty() {
        return result.to_string();
    }
    format!("(({}) ? (Boolean) null : Boolean.valueOf({}))", guards.join(" || "), result)
}

fn binary_op_to_java(
    left: &ogsql_parser::ast::Expr,
    op: &str,
    right: &ogsql_parser::ast::Expr,
    proc: &ProcedureInfo,
) -> String {
    let result = binary_op_to_java_inner(left, op, right, proc);
    if matches!(op, ">" | "<" | ">=" | "<=" | "=" | "==" | "!=" | "<>") {
        return comparison_null_guard(&result, left, right, proc);
    }
    result
}

fn binary_op_to_java_inner(
    left: &ogsql_parser::ast::Expr,
    op: &str,
    right: &ogsql_parser::ast::Expr,
    proc: &ProcedureInfo,
) -> String {
    let mut l = expr_to_java(left, proc);
    let mut r = expr_to_java(right, proc);

    l = maybe_deref_promoted(&l, proc);
    r = maybe_deref_promoted(&r, proc);

    // Unwrap (Number) prefix for arithmetic contexts
    if matches!(op, "*" | "/" | "+" | "-") {
        if l.trim().starts_with("(Number)") && !l.contains(".longValue()") && !l.contains(".doubleValue()") {
            l = format!("((Number) {}).longValue()", l.trim().trim_start_matches("(Number)").trim());
        }
        if r.trim().starts_with("(Number)") && !r.contains(".longValue()") && !r.contains(".doubleValue()") {
            r = format!("((Number) {}).longValue()", r.trim().trim_start_matches("(Number)").trim());
        }
    }

    let is_arith = matches!(op, "*" | "+" | "-" | "/");
    let l_trim = l.trim();
    let r_trim = r.trim();
    let l_is_ts = is_timestamp_or_date_var(&l, proc)
        || l_trim.contains("((java.sql.Timestamp)")
        || l_trim.starts_with("java.sql.Date.valueOf(")
        || l_trim.starts_with("java.sql.Timestamp.valueOf(")
        || l_trim.starts_with("new java.sql.Date(")
        || l_trim.starts_with("new java.sql.Timestamp(");
    let r_is_ts = is_timestamp_or_date_var(&r, proc)
        || r_trim.contains("((java.sql.Timestamp)")
        || r_trim.starts_with("java.sql.Date.valueOf(")
        || r_trim.starts_with("java.sql.Timestamp.valueOf(")
        || r_trim.starts_with("new java.sql.Date(")
        || r_trim.starts_with("new java.sql.Timestamp(");
    if is_arith {
        if op == "-" && (l_is_ts || r_is_ts) {
            if l_is_ts && r_is_ts {
                return format!("(({}).getTime() - ({}).getTime()) / (24 * 60 * 60 * 1000)", l, r);
            }
            if l_is_ts && !r_is_ts {
                // #95: `ts - interval '3 month'` must use minusMonths (not
                // Long.parseLong("3 month")); day/hour units use epoch math.
                if let Some((value_java, unit)) = interval_count_unit(right, proc) {
                    let l_trimmed = l.trim();
                    let date_form =
                        l_trimmed.starts_with("new java.sql.Date") || l_trimmed.starts_with("java.sql.Date.valueOf");
                    match unit.as_str() {
                        "month" => {
                            if date_form {
                                return format!(
                                    "java.sql.Date.valueOf({}.toLocalDate().minusMonths((long)({})))",
                                    l, value_java
                                );
                            }
                            return format!(
                                "java.sql.Timestamp.valueOf({}.toLocalDateTime().minusMonths((long)({})))",
                                l, value_java
                            );
                        }
                        "year" => {
                            if date_form {
                                return format!(
                                    "java.sql.Date.valueOf({}.toLocalDate().minusYears((long)({})))",
                                    l, value_java
                                );
                            }
                            return format!(
                                "java.sql.Timestamp.valueOf({}.toLocalDateTime().minusYears((long)({})))",
                                l, value_java
                            );
                        }
                        "day" => {
                            return format!(
                                "new java.sql.Timestamp({}.getTime() - (long)({}) * 24 * 60 * 60 * 1000)",
                                l, value_java
                            );
                        }
                        _ => {
                            return format!(
                                "new java.sql.Timestamp({}.getTime() - (long)({}) * 60 * 60 * 1000)",
                                l, value_java
                            );
                        }
                    }
                }
                let r_coerced = if r.contains("concat(String.valueOf(\" days\"))") || r.contains("concat(\" days\")") {
                    let stripped =
                        r.replace(".concat(String.valueOf(\" days\"))", "").replace(".concat(\" days\")", "");
                    format!("Long.parseLong(String.valueOf({}))", stripped.trim())
                } else if r == "null" || r.contains("String.valueOf(") || is_string_var(&r, proc) {
                    format!("Long.parseLong(String.valueOf({}))", r)
                } else if is_bigdecimal_var(&r, proc) || r.contains("BigDecimal") {
                    format!("({}).longValue()", r)
                } else {
                    r.clone()
                };
                return format!(
                    "new java.sql.Timestamp({}.getTime() - (long)({}) * 24 * 60 * 60 * 1000)",
                    l, r_coerced
                );
            }
            return format!("new java.sql.Timestamp({}.getTime() - {}.getTime())", l, r);
        }
        if op == "+" && (l_is_ts || r_is_ts) {
            if l_is_ts && !r_is_ts {
                if let Some((value_java, unit)) = interval_count_unit(right, proc) {
                    let l_trimmed = l.trim();
                    let date_form =
                        l_trimmed.starts_with("new java.sql.Date") || l_trimmed.starts_with("java.sql.Date.valueOf");
                    match unit.as_str() {
                        "month" => {
                            if date_form {
                                return format!(
                                    "java.sql.Date.valueOf({}.toLocalDate().plusMonths((long)({})))",
                                    l, value_java
                                );
                            }
                            return format!(
                                "java.sql.Timestamp.valueOf({}.toLocalDateTime().plusMonths((long)({})))",
                                l, value_java
                            );
                        }
                        "year" => {
                            // (#115 review #8): align with month — a java.sql.Date
                            // operand must stay Date (Date has no toLocalDateTime).
                            if date_form {
                                return format!(
                                    "java.sql.Date.valueOf({}.toLocalDate().plusYears((long)({})))",
                                    l, value_java
                                );
                            }
                            return format!(
                                "java.sql.Timestamp.valueOf({}.toLocalDateTime().plusYears((long)({})))",
                                l, value_java
                            );
                        }
                        "day" => {
                            return format!(
                                "new java.sql.Timestamp({}.getTime() + (long)({}) * 24 * 60 * 60 * 1000)",
                                l, value_java
                            );
                        }
                        _ => {
                            return format!(
                                "new java.sql.Timestamp({}.getTime() + (long)({}) * 60 * 60 * 1000)",
                                l, value_java
                            );
                        }
                    }
                }
                let r_coerced = if r.contains("concat(String.valueOf(\" days\"))") || r.contains("concat(\" days\")") {
                    let stripped =
                        r.replace(".concat(String.valueOf(\" days\"))", "").replace(".concat(\" days\")", "");
                    format!("Long.parseLong(String.valueOf({}))", stripped.trim())
                } else if r == "null" || r.contains("String.valueOf(") || is_string_var(&r, proc) {
                    format!("Long.parseLong(String.valueOf({}))", r)
                } else if is_bigdecimal_var(&r, proc) || r.contains("BigDecimal") {
                    format!("({}).longValue()", r)
                } else {
                    r.clone()
                };
                return format!(
                    "new java.sql.Timestamp({}.getTime() + (long)({}) * 24 * 60 * 60 * 1000)",
                    l, r_coerced
                );
            }
            if !l_is_ts && r_is_ts {
                let l_coerced = if l.contains("concat(String.valueOf(\" days\"))") || l.contains("concat(\" days\")") {
                    let stripped =
                        l.replace(".concat(String.valueOf(\" days\"))", "").replace(".concat(\" days\")", "");
                    format!("Long.parseLong(String.valueOf({}))", stripped.trim())
                } else if l == "null" || l.contains("String.valueOf(") || is_string_var(&l, proc) {
                    format!("Long.parseLong(String.valueOf({}))", l)
                } else {
                    l.clone()
                };
                return format!(
                    "new java.sql.Timestamp((long)({}) * 24 * 60 * 60 * 1000 + {}.getTime())",
                    l_coerced, r
                );
            }
        }
        // TOBEFIX-marked nullish operands fold to `0` but keep their marker
        // comment — dropping it would hide the unresolved-name warning
        // (issue #136 batch-4: `/* TOBEFIX */ null + 1` used to become `0 + 1`).
        let fold_nullish = |e: &str| -> String {
            if e.contains("/* TOBEFIX") {
                if let (Some(cs), Some(ce)) = (e.find("/*"), e.find("*/")) {
                    if ce > cs {
                        return format!("{} 0", &e[cs..ce + 2]);
                    }
                }
            }
            "0".to_string()
        };
        if is_nullish_java_expr(&l) && !l_is_ts {
            l = fold_nullish(&l);
        }
        if is_nullish_java_expr(&r) && !r_is_ts {
            r = fold_nullish(&r);
        }

        let l_is_string = looks_string_expr(&l, proc);
        let r_is_string = looks_string_expr(&r, proc);
        if (l_is_string || r_is_string) && !looks_bd_expr(&l) && !looks_bd_expr(&r) {
            // Oracle/Gauss `+` on VARCHAR2 is numeric addition; concat is `||`.
            if l_is_string {
                l = format!("Double.parseDouble(String.valueOf({}))", l);
            }
            if r_is_string {
                r = format!("Double.parseDouble(String.valueOf({}))", r);
            }
        }
    }

    match op {
        "||" => {
            // TOBEFIX-marked operands must keep their marker (and null value)
            // so unresolved-name warnings stay visible; plain nullish operands
            // concat as the empty string as before.
            let l_sv = if l.contains("/* TOBEFIX") {
                format!("String.valueOf({})", l)
            } else if is_nullish_java_expr(&l) {
                "\"\"".to_string()
            } else {
                format!("String.valueOf({})", l)
            };
            let r_sv = if r.contains("/* TOBEFIX") {
                format!("String.valueOf({})", r)
            } else if is_nullish_java_expr(&r) {
                "\"\"".to_string()
            } else {
                format!("String.valueOf({})", r)
            };
            format!("{}.concat({})", l_sv, r_sv)
        }
        "<@" | "@>" => format!("((Object) {}) != null", l),
        "->" => format!("this.jsonbGet({}, {})", l, r),
        "->>" => format!("this.jsonbGetText({}, {})", l, r),
        "=" => {
            // Issue #136 batch-4 F5: `x = NULL` is SQL UNKNOWN for every
            // operand type — never true. Folds to `false` (IF does not
            // run), preserving any TOBEFIX marker on the other operand.
            if is_nullish_java_expr(strip_outer_parens_all(&l)) || is_nullish_java_expr(strip_outer_parens_all(&r)) {
                return null_comparison_result(&l, &r);
            }
            // Issue #144 batch4d: String×数值 / BigDecimal compareTo 适配
            // (Python `_str_expr_num_compare` + is_bd 对偶)，先于 batch4a/级联。
            if let Some(c) = batch4d_compare_fix(&l, &r, left, right, proc, "=") {
                return c;
            }
            // Issue #144 batch4a: numeric-vs-String `=` → numeric comparison
            // (Python `_num_str_equality_fix` 对偶).
            if let Some((nl, nr)) = num_str_equality_fix(&l, &r, left, right, proc) {
                return format!("{} == {}", nl, nr);
            }
            let l_kind = boxed_num_kind(&l, proc);
            let r_kind = boxed_num_kind(&r, proc);
            // Boxed numeric vs numeric literal: Objects.equals compares Java
            // types, so the literal must carry the matching boxed suffix —
            // `Objects.equals(vLong, 0)` is Long vs Integer and always false.
            if let Some(k) = l_kind {
                if let Some(lit) = boxed_literal(&r, k) {
                    return format!("java.util.Objects.equals({}, {})", l, lit);
                }
            }
            if let Some(k) = r_kind {
                if let Some(lit) = boxed_literal(&l, k) {
                    return format!("java.util.Objects.equals({}, {})", lit, r);
                }
            }
            // Same-kind boxed pairs: `==`/`!=` on objects is reference
            // equality — wrong for values outside the Integer cache.
            if let (Some(a), Some(b)) = (l_kind, r_kind) {
                if a == b {
                    return format!("java.util.Objects.equals({}, {})", l, r);
                }
            }
            let l_numeric = is_integer_type(&l, proc) || l.chars().all(|c: char| c.is_ascii_digit());
            let r_numeric = is_integer_type(&r, proc) || r.chars().all(|c: char| c.is_ascii_digit());
            if l_numeric && r_numeric {
                format!("{} == {}", l, r)
            } else if is_string_var(&l, proc) && r.chars().all(|c: char| c.is_ascii_digit()) && !r.is_empty() {
                format!("java.util.Objects.equals({}, \"{}\")", l, r)
            } else if is_string_var(&r, proc) && l.chars().all(|c: char| c.is_ascii_digit()) && !l.is_empty() {
                format!("java.util.Objects.equals(\"{}\", {})", l, r)
            } else {
                format!("java.util.Objects.equals({}, {})", l, r)
            }
        }
        "!=" | "<>" => {
            // Issue #136 batch-4 F5: `x != NULL` / `x <> NULL` is SQL
            // UNKNOWN — never true — even when `x` is a primitive that
            // cannot hold null (batch-1 folded this to `true`, which let
            // `IF p != NULL` run unconditionally; wrong).
            if is_nullish_java_expr(strip_outer_parens_all(&l)) || is_nullish_java_expr(strip_outer_parens_all(&r)) {
                return null_comparison_result(&l, &r);
            }
            // Issue #144 batch4d: String×数值 / BigDecimal compareTo 适配。
            if let Some(c) = batch4d_compare_fix(&l, &r, left, right, proc, op) {
                return c;
            }
            // Issue #144 batch4a: numeric-vs-String `<>` → numeric comparison.
            if let Some((nl, nr)) = num_str_equality_fix(&l, &r, left, right, proc) {
                return format!("{} != {}", nl, nr);
            }
            let l_kind = boxed_num_kind(&l, proc);
            let r_kind = boxed_num_kind(&r, proc);
            if let Some(k) = l_kind {
                if let Some(lit) = boxed_literal(&r, k) {
                    return format!("!java.util.Objects.equals({}, {})", l, lit);
                }
            }
            if let Some(k) = r_kind {
                if let Some(lit) = boxed_literal(&l, k) {
                    return format!("!java.util.Objects.equals({}, {})", lit, r);
                }
            }
            if let (Some(a), Some(b)) = (l_kind, r_kind) {
                if a == b {
                    return format!("!java.util.Objects.equals({}, {})", l, r);
                }
            }
            let l_numeric = is_integer_type(&l, proc) || l.chars().all(|c: char| c.is_ascii_digit());
            let r_numeric = is_integer_type(&r, proc) || r.chars().all(|c: char| c.is_ascii_digit());
            if l_numeric && r_numeric {
                format!("{} != {}", l, r)
            } else {
                format!("!java.util.Objects.equals({}, {})", l, r)
            }
        }
        // Issue #192 round 3: AND/OR in *value* position must preserve
        // SQL three-valued logic (`v := a AND b` with b NULL yields NULL,
        // not false). `_and3`/`_or3` helpers take `Boolean` params so
        // primitive-boolean operands autobox and NULL operands stay NULL;
        // condition boundaries still fold UNKNOWN→false via
        // `Boolean.TRUE.equals` in `bool_expr_to_java`. When BOTH operands
        // are provably non-null (primitive comparisons, literals) the
        // helper adds nothing — emit plain `&&`/`||` instead.
        "AND" => {
            let lj = logic_operand_java(&l);
            let rj = logic_operand_java(&r);
            if java_condition_may_be_null(&lj, proc) || java_condition_may_be_null(&rj, proc) {
                format!("_and3({}, {})", lj, rj)
            } else {
                format!("({} && {})", lj, rj)
            }
        }
        "OR" => {
            let lj = logic_operand_java(&l);
            let rj = logic_operand_java(&r);
            if java_condition_may_be_null(&lj, proc) || java_condition_may_be_null(&rj, proc) {
                format!("_or3({}, {})", lj, rj)
            } else {
                format!("({} || {})", lj, rj)
            }
        }
        "IS" | "IS NOT" => {
            // `x IS [NOT] NULL` on an expression that can never be null
            // (primitive unbox, Math.*, String.valueOf, literals) folds to a
            // constant — `doubleExpr != null` does not compile.
            let is_not = op == "IS NOT";
            let l_nil = is_nullish_java_expr(strip_outer_parens_all(&l));
            let r_nil = is_nullish_java_expr(strip_outer_parens_all(&r));
            if l_nil || r_nil {
                let other = if l_nil { r.as_str() } else { l.as_str() };
                if expr_never_null_java(other, proc) {
                    return (if is_not { "true" } else { "false" }).to_string();
                }
            }
            if is_not {
                format!("{} != {}", l, r)
            } else {
                format!("{} == {}", l, r)
            }
        }
        ">" | "<" | ">=" | "<=" => {
            let l_null = is_nullish_java_expr(&l);
            let r_null = is_nullish_java_expr(&r);
            if l_null || r_null {
                // Ordering vs SQL NULL is UNKNOWN — never true (F5).
                return null_comparison_result(&l, &r);
            }
            // Issue #144 batch4d: String×数值直比 / BigDecimal compareTo /
            // 数字字符串字面量 BigDecimal（Python batch4d 三分支对偶）。
            if let Some(c) = batch4d_compare_fix(&l, &r, left, right, proc, op) {
                return c;
            }
            let l_is_str = looks_string_expr(&l, proc);
            let r_is_str = looks_string_expr(&r, proc);
            if l_is_str || r_is_str {
                // Issue #40: String.compareTo() is lexicographic ("10" < "3").
                // When comparing against a numeric string literal, use BigDecimal.
                let l_numeric_str = l.starts_with('"') && l.trim_matches('"').parse::<f64>().is_ok();
                let r_numeric_str = r.starts_with('"') && r.trim_matches('"').parse::<f64>().is_ok();
                if (l_numeric_str && r_numeric_str)
                    || (l_numeric_str && !r_is_str && !r.contains('.'))
                    || (r_numeric_str && !l_is_str && !l.contains('.'))
                {
                    let cmp_str = match op {
                        ">" => " > 0",
                        "<" => " < 0",
                        ">=" => " >= 0",
                        "<=" => " <= 0",
                        _ => " != 0",
                    };
                    let l_bd = if l_is_str && !l_numeric_str {
                        format!("new java.math.BigDecimal(String.valueOf({}).replace(\"-\", \"\"))", l)
                    } else if !l_is_str {
                        format!("new java.math.BigDecimal({} != null ? String.valueOf({}) : \"0\")", l, l)
                    } else {
                        format!("new java.math.BigDecimal({})", l)
                    };
                    let r_bd = if r_is_str && !r_numeric_str {
                        format!("new java.math.BigDecimal(String.valueOf({}).replace(\"-\", \"\"))", r)
                    } else if !r_is_str {
                        format!("new java.math.BigDecimal({} != null ? String.valueOf({}) : \"0\")", r, r)
                    } else {
                        format!("new java.math.BigDecimal({})", r)
                    };
                    return format!("{}.compareTo({}){}", l_bd, r_bd, cmp_str);
                }
                let cmp_method = match op {
                    ">" => " > 0",
                    "<" => " < 0",
                    ">=" => " >= 0",
                    "<=" => " <= 0",
                    _ => " != 0",
                };
                if l_is_str {
                    format!("{}.compareTo(String.valueOf({})){}", l, r, cmp_method)
                } else {
                    format!("String.valueOf({}).compareTo({}){}", l, r, cmp_method)
                }
            } else if is_bigdecimal_var(&l, proc) || is_bigdecimal_var(&r, proc) {
                let cmp_method = match op {
                    ">" => " > 0",
                    "<" => " < 0",
                    ">=" => " >= 0",
                    "<=" => " <= 0",
                    _ => " != 0",
                };
                let l_bd = wrap_bigdecimal(&l, is_bigdecimal_var(&l, proc), proc);
                let r_bd = wrap_bigdecimal(&r, is_bigdecimal_var(&r, proc), proc);
                format!("{}.compareTo({}){}", l_bd, r_bd, cmp_method)
            } else if l_is_ts || r_is_ts {
                let cmp_method = match op {
                    ">" => " > 0",
                    "<" => " < 0",
                    ">=" => " >= 0",
                    "<=" => " <= 0",
                    _ => " != 0",
                };
                // Review #129 P0-1: operands ending in `.toLocalDate()` yield
                // java.time.LocalDate, which is not a java.util.Date — wrap
                // as Timestamp so compareTo compiles for both Date and
                // Timestamp receivers.
                format!("{}.compareTo({}){}", localdate_operand_to_ts(&l), localdate_operand_to_ts(&r), cmp_method)
            } else {
                // Optional-producing operands (array_position/array_length)
                // unwrap to long regardless of `.get(` presence —
                // safe_long_value would cast the Optional itself to Number.
                if let (Some(lo), Some(ro)) = (optional_numeric_operand(&l), optional_numeric_operand(&r)) {
                    return format!("{} {} {}", lo, op, ro);
                }
                if let Some(lo) = optional_numeric_operand(&l) {
                    let ro = if needs_get_unwrap(&r) { safe_long_value(&r) } else { r.clone() };
                    return format!("{} {} {}", lo, op, unresolved_stub_numeric(&ro));
                }
                if let Some(ro) = optional_numeric_operand(&r) {
                    let lo = if needs_get_unwrap(&l) { safe_long_value(&l) } else { l.clone() };
                    return format!("{} {} {}", unresolved_stub_numeric(&lo), op, ro);
                }
                let has_get_l = needs_get_unwrap(&l);
                let has_get_r = needs_get_unwrap(&r);
                let (l_out, r_out) = if has_get_l || has_get_r {
                    let lo = if has_get_l { safe_long_value(&l) } else { l.clone() };
                    let ro = if has_get_r { safe_long_value(&r) } else { r.clone() };
                    (lo, ro)
                } else {
                    (l.clone(), r.clone())
                };
                // Issue #153: generic-<T> stub operands need a concrete type
                // for ordering operators (they throw anyway).
                format!("{} {} {}", unresolved_stub_numeric(&l_out), op, unresolved_stub_numeric(&r_out))
            }
        }
        "*" if is_bigdecimal_var(&l, proc)
            || is_bigdecimal_var(&r, proc)
            || looks_bd_expr(&l)
            || looks_bd_expr(&r)
            || call_expr_return_type(&l, proc).is_some_and(|t| t.contains("BigDecimal"))
            || call_expr_return_type(&r, proc).is_some_and(|t| t.contains("BigDecimal")) =>
        {
            let l_bd = wrap_bigdecimal(&l, is_bigdecimal_var(&l, proc), proc);
            let r_bd = wrap_bigdecimal(&r, is_bigdecimal_var(&r, proc), proc);
            let inner = format!("{}.multiply({})", l_bd, r_bd);
            null_propagating_arith(&[l.as_str(), r.as_str()], &inner, proc)
        }
        "+" if is_bigdecimal_var(&l, proc)
            || is_bigdecimal_var(&r, proc)
            || looks_bd_expr(&l)
            || looks_bd_expr(&r)
            || call_expr_return_type(&l, proc).is_some_and(|t| t.contains("BigDecimal"))
            || call_expr_return_type(&r, proc).is_some_and(|t| t.contains("BigDecimal")) =>
        {
            let l_bd = wrap_bigdecimal(&l, is_bigdecimal_var(&l, proc), proc);
            let r_bd = wrap_bigdecimal(&r, is_bigdecimal_var(&r, proc), proc);
            let inner = format!("{}.add({})", l_bd, r_bd);
            null_propagating_arith(&[l.as_str(), r.as_str()], &inner, proc)
        }
        "-" if is_bigdecimal_var(&l, proc)
            || is_bigdecimal_var(&r, proc)
            || looks_bd_expr(&l)
            || looks_bd_expr(&r)
            || call_expr_return_type(&l, proc).is_some_and(|t| t.contains("BigDecimal"))
            || call_expr_return_type(&r, proc).is_some_and(|t| t.contains("BigDecimal")) =>
        {
            let l_bd = wrap_bigdecimal(&l, is_bigdecimal_var(&l, proc), proc);
            let r_bd = wrap_bigdecimal(&r, is_bigdecimal_var(&r, proc), proc);
            let inner = format!("{}.subtract({})", l_bd, r_bd);
            null_propagating_arith(&[l.as_str(), r.as_str()], &inner, proc)
        }
        "/" if is_bigdecimal_var(&l, proc)
            || is_bigdecimal_var(&r, proc)
            || looks_bd_expr(&l)
            || looks_bd_expr(&r)
            || call_expr_return_type(&l, proc).is_some_and(|t| t.contains("BigDecimal"))
            || call_expr_return_type(&r, proc).is_some_and(|t| t.contains("BigDecimal")) =>
        {
            let l_bd = wrap_bigdecimal(&l, is_bigdecimal_var(&l, proc), proc);
            let r_bd = wrap_bigdecimal(&r, is_bigdecimal_var(&r, proc), proc);
            let r_safe = if r_bd.chars().all(|c: char| c.is_ascii_digit() || c == '.') && !r_bd.is_empty() {
                r_bd
            } else {
                format!("({}.signum() != 0 ? {} : java.math.BigDecimal.ONE)", r_bd, r_bd)
            };
            let inner = format!("{}.divide({}, 10, java.math.RoundingMode.HALF_UP)", l_bd, r_safe);
            null_propagating_arith(&[l.as_str(), r.as_str()], &inner, proc)
        }

        "^" => {
            let l_pow = as_double_expr(&l);
            let r_pow = as_double_expr(&r);
            let pow = format!("Math.pow({}, {})", l_pow, r_pow);
            if is_bigdecimal_var(&l, proc)
                || is_bigdecimal_var(&r, proc)
                || l.contains("BigDecimal")
                || r.contains("BigDecimal")
                || l.contains(".divide(")
                || r.contains(".divide(")
            {
                format!("java.math.BigDecimal.valueOf({})", pow)
            } else {
                pow
            }
        }
        _ => {
            let has_get_l = needs_get_unwrap(&l);
            let has_get_r = needs_get_unwrap(&r);
            let is_comparison = matches!(op, ">" | "<" | ">=" | "<=");
            let is_arith = matches!(op, "+" | "-" | "*" | "/");
            let (l_out, r_out) = if is_comparison {
                let lo = if has_get_l {
                    let l_base = l.split(".get(").next().unwrap_or(&l);
                    if is_string_var(l_base, proc) {
                        format!("Long.valueOf({}.toString())", l)
                    } else {
                        safe_long_value(&l)
                    }
                } else {
                    l.clone()
                };
                let ro = if has_get_r {
                    let r_base = r.split(".get(").next().unwrap_or(&r);
                    if is_string_var(r_base, proc) {
                        format!("Long.valueOf({}.toString())", r)
                    } else {
                        safe_long_value(&r)
                    }
                } else {
                    r.clone()
                };
                (lo, ro)
            } else if is_arith
                && (has_get_l
                    || has_get_r
                    || optional_numeric_operand(&l).is_some()
                    || optional_numeric_operand(&r).is_some())
            {
                // Optional-producing operands unwrap to long first —
                // safe_long_value would cast the Optional itself to Number.
                let lo = if let Some(u) = optional_numeric_operand(&l) {
                    u
                } else if has_get_l {
                    safe_long_value(&l)
                } else if l.trim().starts_with("(Number)") {
                    format!("({}).longValue()", l)
                } else {
                    l.clone()
                };
                let ro = if let Some(u) = optional_numeric_operand(&r) {
                    u
                } else if has_get_r {
                    safe_long_value(&r)
                } else if r.trim().starts_with("(Number)") {
                    format!("({}).longValue()", r)
                } else {
                    r.clone()
                };
                (lo, ro)
            } else {
                (l.clone(), r.clone())
            };
            let inner = if op == "/"
                && r_out.trim().matches(|c: char| c.is_ascii_digit()).count() > 0
                && r_out.trim().trim_start_matches('-').parse::<i64>().is_ok_and(|v| v == 0)
            {
                format!("({} != 0 ? {} {} {} : 0)", r_out, l_out, op, r_out)
            } else {
                // Issue #153: generic-<T> stub operands need a concrete type
                // for Java arithmetic/comparison operators (they throw anyway).
                let (l_fix, r_fix) = if is_arith || is_comparison {
                    (unresolved_stub_numeric(&l_out), unresolved_stub_numeric(&r_out))
                } else {
                    (l_out.clone(), r_out.clone())
                };
                format!("{} {} {}", l_fix, op, r_fix)
            };
            // Issue #192 round 2: boxed numeric operands may hold NULL — the
            // whole arithmetic expression propagates NULL instead of
            // coercing each operand to the type zero.
            if is_arith {
                null_propagating_arith(&[l.as_str(), r.as_str()], &inner, proc)
            } else {
                inner
            }
        }
    }
}

fn unary_op_to_java(op: &str, operand: &ogsql_parser::ast::Expr, proc: &ProcedureInfo) -> String {
    let inner = expr_to_java(operand, proc);
    if is_nullish_java_expr(&inner) {
        if op == "-" && is_timestamp_or_date_var(&inner, proc) {
            return "null".to_string();
        }
        if op == "NOT" {
            return "true".to_string();
        }
        return "0".to_string();
    }
    match op {
        // P1-4 (review #129): BigDecimal has no Java unary minus — use negate().
        // batch5f: `looks_bd_expr` 覆盖链式方法（`.setScale(`/`.add(` 等）上的 BD
        // 顶层表达式，对偶 Python `_expr_top_is_bd`。
        "-" if is_bigdecimal_var(&inner, proc) || inner.contains("BigDecimal") || looks_bd_expr(&inner) => {
            null_propagating_arith(&[inner.as_str()], &format!("({}).negate()", inner), proc)
        }
        // batch5f (Python UnaryOp 对偶): 一元 +/- 作用于 Object（Map.get()）
        // 实参时裸 `-x` 不合法 —— Number 解箱取 doubleValue。
        "-" | "+" if inner.contains(".get(") && !is_primitive_producing(&inner) => {
            let num = format!("((Number) ({} != null ? {} : 0)).doubleValue()", inner, inner);
            if op == "-" {
                format!("-{}", num)
            } else {
                num
            }
        }
        // Issue #153: generic-<T> stub needs a concrete numeric/boolean type
        // for unary operators (it throws anyway).
        "-" | "+" if inner.contains("fluxgaussUnresolvedFn(") => {
            if op == "-" {
                format!("(-(long) ({}))", inner)
            } else {
                format!("((long) ({}))", inner)
            }
        }
        "NOT" if inner.contains("fluxgaussUnresolvedFn(") => format!("!((Boolean) ({}))", inner),
        "-" => null_propagating_arith(&[inner.as_str()], &format!("(-{})", inner), proc),
        "NOT" => {
            if !java_condition_may_be_null(&inner, proc) {
                format!("!{}", inner)
            } else {
                // Issue #192 round 3: `NOT NULL` is NULL in SQL 3VL — the
                // `_not3` helper preserves it (value position); condition
                // boundaries still fold UNKNOWN→false via
                // `Boolean.TRUE.equals`. `Boolean` param autoboxes
                // primitive operands safely.
                format!("_not3({})", logic_operand_java(&inner))
            }
        }
        _ => format!("{}{}", op, inner),
    }
}

/// True when `s`'s outermost value is `java.time.LocalDate`: the first
/// top-level `.toLocalDate()` is followed only by LocalDate-returning
/// method calls (`plus*`/`minus*`/`with*`). Substring vetoes are unsafe —
/// `new java.sql.Date(...).toLocalDate().plusMonths(x)` still yields
/// LocalDate even though it contains `java.sql.Date.valueOf(`, while
/// `String.valueOf(x.toLocalDate())` or `x.toLocalDate().toString()` do
/// not (review #129 §3-A).
fn expr_yields_localdate(s: &str) -> bool {
    let Some(pos) = s.find(".toLocalDate()") else {
        return false;
    };
    let mut rest = s[pos + ".toLocalDate()".len()..].trim_start();
    while !rest.is_empty() {
        if !rest.starts_with('.') {
            return false;
        }
        rest = &rest[1..];
        let name_len = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len());
        let name = &rest[..name_len];
        if !(name.starts_with("plus") || name.starts_with("minus") || name.starts_with("with")) {
            return false;
        }
        rest = rest[name_len..].trim_start();
        if !rest.starts_with('(') {
            return false;
        }
        let mut depth = 0usize;
        let mut close = None;
        for (i, c) in rest.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        match close {
            Some(i) => rest = rest[i + 1..].trim_start(),
            None => return false,
        }
    }
    true
}

/// Wrap an expression that yields `java.time.LocalDate` (temporal lowering
/// ends in `.toLocalDate()`) into a `java.sql.Timestamp` so it can be passed
/// to `java.util.Date`/`Timestamp.compareTo` and `SimpleDateFormat.format`.
/// No-op for expressions already producing a Date/Timestamp.
fn localdate_operand_to_ts(s: &str) -> String {
    let t = s.trim();
    if expr_yields_localdate(t)
        && !t.starts_with("new java.sql.Timestamp")
        && !t.starts_with("new java.sql.Date.valueOf")
    {
        format!("new java.sql.Timestamp(java.sql.Date.valueOf({}).getTime())", t)
    } else {
        s.to_string()
    }
}

/// PL/SQL collection indices are 1-based and typically `Long`/`Integer`
/// boxed or `long` arithmetic — a bare `(int)(expr)` cast fails javac on
/// boxed types (`Long`↛`int` in one cast). `(int)(long)(expr)` is legal for
/// every integral shape: primitives widen/narrow, boxed types unbox first.
/// String-typed indices (e.g. `vParamName` used as `pIParamList(vParamName)`)
/// additionally route through `Long.parseLong` — `(long)(String)` does not
/// compile (issue #144 batch5 carrier, AutoSendMailService).
pub(crate) fn coll_idx_java(idx: &str, proc: &ProcedureInfo) -> String {
    let t = idx.trim();
    let numeric_method = t.ends_with(".length()")
        || t.ends_with(".size()")
        || t.contains(".longValue()")
        || t.contains(".intValue()")
        || t.contains(".doubleValue()")
        || t.contains("parseLong(")
        || t.contains("parseInt(")
        || t.contains("parseDouble(");
    let string_idx = !numeric_method
        && (t.starts_with('"')
            || t.starts_with('\'')
            || t.contains("String.valueOf(")
            || looks_like_string_expr(t)
            || resolve_var_java_type(t, proc).map(|ty| ty.contains("String")).unwrap_or(false));
    if string_idx {
        return format!("(int) Long.parseLong(String.valueOf({}))", t);
    }
    let cast = format!("(int)(long)({})", idx);
    // Issue #192 round 3: a NULL-propagating index (`vI + 1` ternary)
    // unboxes inside `(int)(long)` → NPE. Index targets are primitive
    // (`final int _collIdxN`, `.get(int)`), so NULL degrades to 0 — the
    // downstream `.get(-1)`/bounds check still rejects it, matching the
    // engine's primitive-context zero-coercion compromise.
    if expr_may_be_null_java(t, proc) {
        format!("(java.util.Objects.isNull({}) ? 0 : {})", t, cast)
    } else {
        cast
    }
}

/// Issue #124: lower PL/SQL collection pseudo-methods used in expression
/// position (`coll.EXISTS(i)`, `coll.NEXT(i)`, ...) to List operations.
/// Returns the Java expression; indices stay 1-based per PL/SQL semantics.
fn collection_expr_method(method: &str, obj: &str, jargs: &[String], proc: &ProcedureInfo) -> String {
    let var = snake_to_camel(obj);
    let deref = proc.parameters.iter().any(|p| p.name.eq_ignore_ascii_case(obj) && p.is_out())
        || proc.out_local_vars.contains_key(&obj.to_lowercase());
    let base = if deref { format!("{}.get()", var) } else { var };
    let idx = jargs.first().map(|s| s.as_str()).unwrap_or("1");
    // Issue #192 r3: a NULL-yielding index must not reach the unboxing
    // bounds arithmetic — guard first (`||`/`?:` short-circuit).
    let idx_null = !null_guard_clauses(&[idx], proc).is_empty();
    match method {
        "EXISTS" => {
            if idx_null {
                format!(
                    "(({}) ? false : (({}) >= 1 && ({}) <= ({}).size()))",
                    null_guard_clauses(&[idx], proc).join(" || "),
                    idx,
                    idx,
                    base
                )
            } else {
                format!("(({}) >= 1 && ({}) <= ({}).size())", idx, idx, base)
            }
        }
        // Box both ternary arms as Long (review #129 P2): mixing a primitive
        // numeric with `null` produces uncompilable or unboxing-surprise code.
        "NEXT" => {
            if idx_null {
                format!(
                    "(({}) ? null : ((({}) + 1) <= ({}).size() ? java.lang.Long.valueOf(({}) + 1) : null))",
                    null_guard_clauses(&[idx], proc).join(" || "),
                    idx,
                    base,
                    idx
                )
            } else {
                format!("((({}) + 1) <= ({}).size() ? java.lang.Long.valueOf(({}) + 1) : null)", idx, base, idx)
            }
        }
        "PRIOR" => {
            if idx_null {
                format!(
                    "(({}) ? null : ((({}) - 1) >= 1 ? java.lang.Long.valueOf(({}) - 1) : null))",
                    null_guard_clauses(&[idx], proc).join(" || "),
                    idx,
                    idx
                )
            } else {
                format!("((({}) - 1) >= 1 ? java.lang.Long.valueOf(({}) - 1) : null)", idx, idx)
            }
        }
        "COUNT" => format!("({}).size()", base),
        "FIRST" => format!("(({}).isEmpty() ? null : java.lang.Long.valueOf(1))", base),
        "LAST" => format!("(({}).isEmpty() ? null : java.lang.Long.valueOf(({}).size()))", base, base),
        _ => format!("/* TOBEFIX: coll.{} */ null", method.to_lowercase()),
    }
}

fn function_call_to_java(name: &str, args: &[ogsql_parser::ast::Expr], proc: &ProcedureInfo) -> String {
    {
        let name_parts: Vec<&str> = name.split('.').collect();
        // ogsql parses `map_object.count(m)` — COUNT is a SQL keyword — as
        // `count(map_object, m)`: the ADT qualifier lands in arg position
        // and the aggregate fallback would silently emit `/* aggregate:COUNT */ 0`.
        // Recover the map_object builtin before that path (#177).
        if name_parts.len() == 1
            && name_parts[0].eq_ignore_ascii_case("count")
            && args.len() >= 2
            && matches!(
                &args[0],
                ogsql_parser::ast::Expr::ColumnRef(parts)
                    if parts.last().is_some_and(|p| p.eq_ignore_ascii_case("map_object"))
            )
        {
            let recv = expr_to_java(&args[1], proc);
            let recv = recv.trim().strip_suffix(".get()").map(|s| s.trim_end().to_string()).unwrap_or(recv);
            return format!("_adCount({})", recv);
        }
        // GaussDB `map_object` map ADT builtins (issue #167): the type's
        // package functions have no Java callee — lower them onto the
        // `Map<String, Object>` representation directly instead of emitting
        // a `fluxgaussUnresolvedFn` throw.
        //   map_object.map_object()      → new HashMap
        //   map_object.map_value(m,'k')  → ((Map) m).get("k")
        //   map_object.count(m)          → ((Map) m).size()
        if name_parts.len() >= 2 && name_parts[name_parts.len() - 2].eq_ignore_ascii_case("map_object") {
            let func = name_parts.last().unwrap_or(&"").to_ascii_uppercase();
            let margs: Vec<String> = args.iter().map(|a| expr_to_java(a, proc)).collect();
            let lowered = match func.as_str() {
                "MAP_OBJECT" if margs.is_empty() => Some("new java.util.HashMap<String, Object>()".to_string()),
                // OUT/INOUT map params render `<ref>.get()`; hand the helper
                // the AtomicReference itself so a null referent reads as
                // null/0 instead of NPE (#177). The `.get(` suffix is kept
                // verbatim so downstream type-coercion patterns
                // (`BigDecimal.valueOf(((Number) …).longValue())` etc.)
                // still recognize the expression shape.
                "MAP_VALUE" if margs.len() >= 2 => {
                    let recv = margs[0]
                        .trim()
                        .strip_suffix(".get()")
                        .map(|s| s.trim_end().to_string())
                        .unwrap_or_else(|| margs[0].clone());
                    Some(format!("(_adMap({}) == null ? null : _adMap({}).get({}))", recv, recv, margs[1]))
                }
                "COUNT" if !margs.is_empty() => {
                    let recv = margs[0]
                        .trim()
                        .strip_suffix(".get()")
                        .map(|s| s.trim_end().to_string())
                        .unwrap_or_else(|| margs[0].clone());
                    Some(format!("_adCount({})", recv))
                }
                _ => None,
            };
            if let Some(out) = lowered {
                return out;
            }
        }
        if name_parts.len() == 1 && args.len() == 1 {
            let snake_name = name_parts[0];
            // Issue #124: resolve through local vars, params, package vars and
            // OUT-promoted vars so typed collections lower to List.get(i-1).
            let list_type = resolve_var_java_type(snake_name, proc);
            let type_str = list_type.as_deref().unwrap_or("");
            let is_list = type_str.contains("List")
                || (type_str == "Object" && {
                    let n = snake_name.to_lowercase();
                    n.contains("array")
                        || n.contains("list")
                        || n.contains("spectrum")
                        || n.ends_with("_arr")
                        || n.ends_with("arr")
                });
            if is_list {
                let var_java = snake_to_camel(snake_name);
                let idx = expr_to_java(&args[0], proc);
                // Untyped/Object vars lower through a `List<?>` cast whose
                // element type is unknowable — keep the bare `.get` so
                // downstream `(String)`/`(Number)` cast rules still match the
                // `.get(` shape (review #129 R2).
                if type_str.is_empty() || type_str == "Object" {
                    return format!("((java.util.List<?>) {}).get({} - 1)", var_java, coll_idx_java(&idx, proc));
                }
                let base =
                    if is_out_param(snake_name, proc) || proc.out_local_vars.contains_key(&snake_name.to_lowercase()) {
                        format!("{}.get()", var_java)
                    } else {
                        var_java
                    };
                // Bounds-guarded read (review #129): Oracle raises
                // INDEX_OUT_OF_BOUNDS on missing elements, but generated
                // callers/tests treat collection reads as nullable — emit
                // `null` instead of crashing on `List.get`. Only applied to
                // typed lists so the ternary yields the concrete element type.
                // Issue #192 r3: a NULL-yielding index (null-propagating
                // arith ternary) must not reach the `>= 1`/`<= size`
                // unboxing comparisons — `||` short-circuit yields NULL.
                let idx_guards = null_guard_clauses(&[idx.as_str()], proc);
                if idx_guards.is_empty() {
                    return format!(
                        "(({}) >= 1 && ({}) <= ({}).size() ? {}.get({} - 1) : null)",
                        idx,
                        idx,
                        base,
                        base,
                        coll_idx_java(&idx, proc)
                    );
                }
                return format!(
                    "(({}) || ({}) < 1 || ({}) > ({}).size() ? null : {}.get({} - 1))",
                    idx_guards.join(" || "),
                    idx,
                    idx,
                    base,
                    base,
                    coll_idx_java(&idx, proc)
                );
            }
            // Map-backed collections (numtabletype/varchar_table 族,
            // `INDEX BY`/`TABLE OF` 未解析类型 → Map<String,Object>):
            // `coll(i)` 元素读降级为 `.get(String.valueOf(i))`（Python
            // `_expr_to_java` 对偶），`.count` 由 FieldAccess 的 Map 分支
            // 走 `.size()`。
            if type_str.contains("Map") {
                let var_java = snake_to_camel(snake_name);
                let idx = expr_to_java(&args[0], proc);
                let base =
                    if is_out_param(snake_name, proc) || proc.out_local_vars.contains_key(&snake_name.to_lowercase()) {
                        format!("{}.get()", var_java)
                    } else {
                        var_java
                    };
                return format!("({}).get(String.valueOf({}))", base, idx);
            }
        }
        // Issue #124: collection pseudo-methods in expression position —
        // coll.EXISTS(i) / NEXT(i) / PRIOR(i) / COUNT / FIRST / LAST.
        if name_parts.len() == 2 {
            let meth = name_parts[1].to_uppercase();
            if matches!(meth.as_str(), "EXISTS" | "NEXT" | "PRIOR" | "COUNT" | "FIRST" | "LAST") {
                if let Some(t) = resolve_var_java_type(name_parts[0], proc) {
                    if t.contains("List") {
                        let margs: Vec<String> = args.iter().map(|a| expr_to_java(a, proc)).collect();
                        return collection_expr_method(&meth, name_parts[0], &margs, proc);
                    }
                }
            }
        }
    }
    let upper = name.to_uppercase();
    let jargs: Vec<String> = args.iter().map(|a| expr_to_java(a, proc)).collect();
    match upper.as_str() {
        "NVL" | "COALESCE" if jargs.len() >= 2 => {
            // The rendered arg0 may be a null-safe BigDecimal ternary that
            // is_bigdecimal_var cannot resolve textually — looks_bd_expr
            // catches the `new BigDecimal(`/`.setScale(` markers so the int
            // literal else-arm is promoted to BigDecimal.valueOf instead of
            // producing an `int`/`BigDecimal` ternary type error.
            let else_val = if (is_bigdecimal_var(&jargs[0], proc) || (looks_bd_expr(&jargs[0]) && !produces_double(&jargs[0])))
                && jargs[1].trim().chars().all(|c| c.is_ascii_digit())
            {
                format!("java.math.BigDecimal.valueOf({})", java_int_lit(&jargs[1]))
            } else {
                jargs[1].clone()
            };
            let arg0 = jargs[0].trim();
            // Issue #136-A2: NVL/COALESCE on a primitive-emitted IN param —
            // the arg can never be null, so the result is the arg itself,
            // boxed so downstream `((Number)..)` casts still compile.
            if is_primitive_emitted_param(arg0, proc) {
                let sig = proc
                    .parameters
                    .iter()
                    .find(|p| {
                        !p.is_out()
                            && (crate::naming::snake_to_camel(&p.name) == arg0.trim()
                                || p.name.eq_ignore_ascii_case(arg0.trim()))
                    })
                    .map(|p| crate::generate::service::in_param_signature_type(p, proc));
                let boxed = match sig {
                    Some("long") => "java.lang.Long.valueOf",
                    Some("int") => "java.lang.Integer.valueOf",
                    Some("double") => "java.lang.Double.valueOf",
                    Some("float") => "java.lang.Float.valueOf",
                    Some("boolean") => "java.lang.Boolean.valueOf",
                    _ => "",
                };
                if !boxed.is_empty() {
                    return format!("{}({})", boxed, arg0);
                }
            }
            let arg0_is_ar = proc.out_local_vars.iter().any(|(k,_)|
                k.to_lowercase().replace("_", "") == arg0.to_lowercase().replace("_", ""))
                || proc.parameters.iter().any(|p| p.is_out()
                    && p.name.to_lowercase().replace("_", "") == arg0.to_lowercase().replace("_", ""));
            let true_val = if arg0_is_ar {
                format!("{}.get()", arg0)
            } else {
                arg0.to_string()
            };
            // Optional producers (ARRAY_LENGTH etc.) yield Integer — box a
            // numeric else-branch too or the ternary unboxes to int and
            // downstream ((Number)..) coercions fail to compile.
            let mut else_val = if jargs[0].trim().starts_with("java.util.Optional")
                && else_val.chars().all(|c| c.is_ascii_digit())
                && !else_val.is_empty()
            {
                format!("java.lang.Integer.valueOf({})", else_val)
            } else {
                else_val
            };
            // Issue #136 batch-4 F5: a boxed `Long` arg0 with a bare integer
            // else literal (`NVL(p_value, 3600)`) must align the literal to
            // `3600L` — `Long` vs `int` in a ternary is legal but the spec'd
            // numeric type is Long, and the suffix keeps the else branch
            // primitive-wide so the arg0 branch only unboxes when non-null.
            if let Some(vt) = resolve_var_java_type(arg0, proc) {
                if vt == "Long"
                    && else_val.chars().all(|c| c.is_ascii_digit())
                    && !else_val.is_empty()
                    && !else_val.ends_with(['L', 'l'])
                {
                    else_val = format!("{}L", else_val);
                }
            }
            // arg0 can never be null (primitive unbox, Math.*, String.valueOf,
            // literals) — `arg0 != null` does not compile on primitives, and
            // the condition is constant-true anyway.
            if expr_never_null_java(arg0, proc) {
                return format!("(true ? {} : {})", true_val, else_val);
            }
            format!("({} != null ? {} : {})", arg0, true_val, else_val)
        }
        "UPPER" => format!("String.valueOf({}).toUpperCase()", jargs.first().map(|s| s.as_str()).unwrap_or("\"\"")),
        // XML functions in FunctionCall form (#verify16): GETSTRINGVAL semantics —
        // value as text; XMLCONCAT routes through the service's _xmlConcat helper.
        "GETSTRINGVAL" => format!("String.valueOf({})", jargs.first().map(|s| s.as_str()).unwrap_or("null")),
        "XMLPARSE" => format!("String.valueOf({})", jargs.first().map(|s| s.as_str()).unwrap_or("null")),
        // PR #143 review: EXTRACTVALUE(xml, xpath) must evaluate the XPath
        // against the XML argument — previously it returned the XPath string
        // itself (jargs[1]). Routes through the service's _extractValue helper.
        "EXTRACTVALUE" => format!(
            "_extractValue({}, {})",
            jargs.first().map(|s| s.as_str()).unwrap_or("null"),
            jargs.get(1).map(|s| s.as_str()).unwrap_or("null")
        ),
        "XMLCONCAT" if !jargs.is_empty() => format!("_xmlConcat({})", jargs.join(", ")),
        // #112: `quote_literal(x)` must not degrade to a TOBEFIX null placeholder
        // (callers concat it into SQL strings — a null NPEs at runtime).
        "QUOTE_LITERAL" => format!(
            // (#115 review #5): escape single quotes so the value can be
            // embedded in a SQL string literal without breaking out of it.
            "String.valueOf({}).replace(\"'\", \"''\")",
            jargs.first().map(|s| s.as_str()).unwrap_or("\"\"")
        ),
        // #112: clock_timestamp()/statement_timestamp() are timestamps, not nulls
        "CLOCK_TIMESTAMP" | "STATEMENT_TIMESTAMP" | "TRANSACTION_TIMESTAMP" => {
            "new java.sql.Timestamp(System.currentTimeMillis())".to_string()
        }
        "LOWER" => format!("String.valueOf({}).toLowerCase()", jargs.first().map(|s| s.as_str()).unwrap_or("\"\"")),
        // Issue #136 batch-5 R2: `null.trim()`/`null.length()` do not compile
        // (`<null>` dereference) — SQL NULL propagates, so the call lowers to
        // `null` when the receiver arg is the null literal.
        "TRIM" => {
            let a = jargs.first().map(|s| s.as_str()).unwrap_or("\"\"");
            if a.trim() == "null" { "null".into() } else { format!("{}.trim()", a) }
        }
        "LENGTH" | "LENGTHB" => {
            let a = jargs.first().map(|s| s.as_str()).unwrap_or("\"\"");
            if a.trim() == "null" {
                "null".into()
            } else if upper == "LENGTHB" {
                // Oracle/openGauss `lengthb` = octet length, not char count.
                format!("String.valueOf({}).getBytes(java.nio.charset.StandardCharsets.UTF_8).length", a)
            } else {
                format!("{}.length()", a)
            }
        }
        "INTERVALTONUM" | "INTERVAL_TO_NUM" => {
            jargs.first().cloned().unwrap_or_else(|| "0L".to_string())
        }
        "ABS" => {
            let arg = jargs.first().map(|s| s.as_str()).unwrap_or("0");
            if is_bigdecimal_var(arg, proc) {
                null_safe_bd_call(arg, format!("{}.abs()", arg), proc)
            } else {
                format!("Math.abs({})", parse_string_math_arg(arg, proc))
            }
        }
        "FLOOR" => format!("Math.floor({})", parse_string_math_arg(jargs.first().map(|s| s.as_str()).unwrap_or("0"), proc)),
        "CEIL" | "CEILING" => {
            let arg = jargs.first().map(|s| s.as_str()).unwrap_or("0");
            if is_bigdecimal_var(arg, proc) {
                null_safe_bd_call(arg, format!("{}.setScale(0, java.math.RoundingMode.CEILING)", arg), proc)
            } else {
                format!("Math.ceil({})", parse_string_math_arg(arg, proc))
            }
        }
        "ROUND" => {
            if jargs.len() >= 2 {
                let arg = jargs[0].as_str();
                if is_bigdecimal_var(arg, proc) {
                    let scale_int = if is_bigdecimal_var(&jargs[1], proc) {
                        format!("{}.intValue()", jargs[1])
                    } else {
                        // NULL scale cannot reach setScale (primitive int) —
                        // degrade to 0 like other primitive-target contexts.
                        coll_idx_java(&jargs[1], proc)
                    };
                    null_safe_bd_call(arg, format!("{}.setScale({}, java.math.RoundingMode.HALF_UP)", arg, scale_int), proc)
                } else {
                    let scale_dbl = if is_bigdecimal_var(&jargs[1], proc) && !produces_double(&jargs[1]) {
                        format!("{}.doubleValue()", jargs[1])
                    } else {
                        parse_string_math_arg(&jargs[1], proc)
                    };
                    format!("Math.round({} * Math.pow(10, {})) / Math.pow(10, {})", parse_string_math_arg(arg, proc), scale_dbl, scale_dbl)
                }
            } else {
                let arg = jargs.first().map(|s| s.as_str()).unwrap_or("0");
                if is_bigdecimal_var(arg, proc) {
                    null_safe_bd_call(arg, format!("{}.setScale(0, java.math.RoundingMode.HALF_UP)", arg), proc)
                } else {
                    format!("Math.round({})", parse_string_math_arg(arg, proc))
                }
            }
        }
        "POWER" | "POW" if jargs.len() >= 2 => format!("Math.pow({}, {})", as_double_expr(&jargs[0]), as_double_expr(&jargs[1])),
        "SQRT" => format!("Math.sqrt({})", as_double_expr(jargs.first().map(|s| s.as_str()).unwrap_or("0"))),
        "SIGN" => format!("Math.signum({})", as_double_expr(jargs.first().map(|s| s.as_str()).unwrap_or("0"))),
        "RADIANS" => format!("Math.toRadians({})", as_double_expr(jargs.first().map(|s| s.as_str()).unwrap_or("0"))),
        "DEGREES" => format!("Math.toDegrees({})", as_double_expr(jargs.first().map(|s| s.as_str()).unwrap_or("0"))),
        "SIN" => format!("Math.sin({})", as_double_expr(jargs.first().map(|s| s.as_str()).unwrap_or("0"))),
        "COS" => format!("Math.cos({})", as_double_expr(jargs.first().map(|s| s.as_str()).unwrap_or("0"))),
        "TAN" => format!("Math.tan({})", as_double_expr(jargs.first().map(|s| s.as_str()).unwrap_or("0"))),
        "ASIN" => format!("Math.asin({})", as_double_expr(jargs.first().map(|s| s.as_str()).unwrap_or("0"))),
        "ACOS" => format!("Math.acos({})", as_double_expr(jargs.first().map(|s| s.as_str()).unwrap_or("0"))),
        "ATAN" => format!("Math.atan({})", as_double_expr(jargs.first().map(|s| s.as_str()).unwrap_or("0"))),
        "ATAN2" if jargs.len() >= 2 => format!("Math.atan2({}, {})", as_double_expr(&jargs[0]), as_double_expr(&jargs[1])),
        "LN" | "LOG" if jargs.len() == 1 => format!("Math.log({})", as_double_expr(jargs.first().map(|s| s.as_str()).unwrap_or("1"))),
        "LOG10" => format!("Math.log10({})", as_double_expr(jargs.first().map(|s| s.as_str()).unwrap_or("1"))),
        "EXP" => format!("Math.exp({})", as_double_expr(jargs.first().map(|s| s.as_str()).unwrap_or("0"))),
        "PI" | "PG_PI" => "Math.PI".into(),
        "RANDOM" => "Math.random()".into(),
        "MOD" if jargs.len() >= 2 => format!("({} % {})", parse_string_math_arg(&jargs[0], proc), parse_string_math_arg(&jargs[1], proc)),
        "GREATEST" if !jargs.is_empty() => {
            jargs.iter().skip(1).fold(jargs[0].clone(), |acc, arg| format!("Math.max({}, {})", acc, arg))
        }
        "LEAST" if !jargs.is_empty() => {
            jargs.iter().skip(1).fold(jargs[0].clone(), |acc, arg| format!("Math.min({}, {})", acc, arg))
        }
        "REPLACE" if jargs.len() >= 3 => {
            let s = jargs[0].trim();
            let a1 = jargs[1].trim();
            let a2 = jargs[2].trim();
            // Review #129 S2r: nullable reads come in two shapes — List.get
            // element reads AND Map.getOrDefault record-field reads (the
            // latter dominates the delivery corpus). Guard both.
            let is_nullable_read = |a: &str| a.contains(".get(") || a.contains("getOrDefault(");
            let has_get = is_nullable_read(a1) || is_nullable_read(a2);
            // batch5f (Python `replace` args wrap 对偶): String.replace(
            // CharSequence,CharSequence) — `.get()`/Object 实参需
            // String.valueOf（replace(Object,..) 只匹配 char 重载）。只在实参
            // 本身未被 String.valueOf 包裹时加包（内层索引实参可含
            // String.valueOf(i)，不能用子串判断防重复包装）。
            let wrap_replace_arg = |a: &str| -> String {
                let ta = a.trim();
                if (ta.contains(".get(") || infer_arg_type_from_expr(ta, proc) != "String")
                    && !ta.starts_with("String.valueOf(")
                    && !ta.starts_with('"')
                {
                    format!("String.valueOf({})", a)
                } else {
                    a.to_string()
                }
            };
            let w1 = wrap_replace_arg(&jargs[1]);
            let w2 = wrap_replace_arg(&jargs[2]);
            // Issue #136 batch-4 F4: an Object-typed receiver has no
            // `.replace` — wrap in String.valueOf (S2 pattern) unless the
            // receiver is already known-String.
            let recv = {
                let known_string = s.starts_with('"')
                    || s.starts_with('\'')
                    || s.contains("String.valueOf")
                    || s.ends_with(".toString()")
                    || resolve_var_java_type(s, proc).is_some_and(|t| t == "String" || t == "java.lang.String");
                if known_string { s.to_string() } else { format!("String.valueOf({})", s) }
            };
            if has_get {
                // Review #129 S2: PL/SQL string functions return NULL when any
                // arg is NULL — `String.valueOf(null)` would silently replace
                // the literal "null" text. Emit an explicit NULL short-circuit
                // and only String.valueOf the untyped `.get` args
                // (capture-of-? is not a CharSequence).
                format!(
                    "(({}) == null || ({}) == null || ({}) == null ? null : ({}).replace({}, {}))",
                    s, a1, a2, recv, w1, w2
                )
            } else {
                format!("{}.replace({}, {})", recv, w1, w2)
            }
        }
        "SUBSTRING" | "SUBSTR" => {
            let wrap_s = |s: &str| -> String {
                if s.starts_with('"') || s.starts_with('\'') {
                    s.to_string()
                } else {
                    let needs_parens = s.contains(" + ") || s.contains(" - ") || s.contains(" * ") || s.contains(" / ");
                    if needs_parens {
                        format!("(String.valueOf({}))", s)
                    } else {
                        format!("String.valueOf({})", s)
                    }
                }
            };
            if jargs.len() >= 3 {
                let s = wrap_s(&jargs[0]);
                let start = &jargs[1];
                let len = &jargs[2];
                let start_cast = substr_index_cast(start, proc);
                let len_cast = substr_index_cast(len, proc);
                // Oracle/openGauss: substr(s, start, len<=0) is NULL (verified
                // on the target instance via `is null`), not "". Emit the
                // null branch explicitly — clamping to "" would change
                // downstream `is null` / `=` three-valued logic.
                substr3_null_guarded(&s, start, len, &start_cast, &len_cast, proc)
            } else if jargs.len() >= 2 {
                let s = wrap_s(&jargs[0]);
                let start = &jargs[1];
                let start_cast = substr_index_cast(start, proc);
                let body = format!("{}.substring(Math.min({}.length(), Math.max(0, {} - 1)))", s, s, start_cast);
                if expr_may_be_null_java(start, proc) {
                    format!("(java.util.Objects.isNull({}) ? null : ({}))", start, body)
                } else {
                    body
                }
            } else {
                "null".into()
            }
        }
        // `substrb` is a real target-DB function with BYTE semantics — slice
        // UTF-8 bytes via the `_substrb` helper (len<=0 → NULL, same rule).
        "SUBSTRB" if jargs.len() >= 2 => {
            let s = &jargs[0];
            let start = &jargs[1];
            let start_cast = substr_index_cast(start, proc);
            if jargs.len() >= 3 {
                let len = &jargs[2];
                let len_cast = substr_index_cast(len, proc);
                format!("_substrb({}, {}, {})", s, start_cast, len_cast)
            } else {
                format!("_substrb({}, {}, null)", s, start_cast)
            }
        }
        "SPLIT_PART" if jargs.len() >= 3 => format!("((String[]){}.split({}))[{} - 1]", jargs[0], jargs[1], jargs[2]),
        "TO_CHAR" => {
            if jargs.len() >= 2 {
                let arg = jargs.first().map(|s| s.as_str()).unwrap_or("null");
                let raw_fmt = jargs.get(1).map(|s| s.as_str()).unwrap_or("");
                let fmt_clean = raw_fmt.trim_matches('"').trim_matches('\'').to_lowercase();
                let has_date_token = fmt_clean.contains("yyyy") || fmt_clean.contains("yy") || fmt_clean.contains("mm") || fmt_clean.contains("mon") || fmt_clean.contains("dd") || fmt_clean.contains("hh") || fmt_clean.contains("mi") || fmt_clean.contains("ss");
                if has_date_token {
                    let mut java_fmt = fmt_clean.clone();
                    let date_pats = [
                        ("yyyy", "yyyy"), ("yy", "yy"), ("mm", "MM"), ("mon", "MMM"), ("month", "MMMM"),
                        ("dd", "dd"), ("dy", "EEE"), ("day", "EEEE"),
                        ("hh24", "HH"), ("hh12", "hh"), ("hh", "HH"),
                        ("mi", "mm"), ("ss", "ss"), ("ff3", "SSS"), ("ms", "SSS"),
                    ];
                    for (sql_pat, java_pat) in &date_pats {
                        java_fmt = java_fmt.replace(sql_pat, java_pat);
                    }
                    // Review #129 P0-1: `.toLocalDate()` operands are
                    // java.time.LocalDate — SimpleDateFormat.format(Object)
                    // accepts them at compile time but throws at runtime;
                    // route through Timestamp instead.
                    let fmt_arg = localdate_operand_to_ts(arg);
                    if is_timestamp_or_date_var(arg, proc)
                        || arg.contains("Timestamp")
                        || arg.contains("currentTimeMillis")
                        || fmt_arg != arg
                    {
                        format!("new java.text.SimpleDateFormat(\"{}\").format({})", java_fmt, fmt_arg)
                    } else {
                        format!("new java.text.SimpleDateFormat(\"{}\").format(new java.util.Date(java.sql.Timestamp.valueOf(String.valueOf({})).getTime()))", java_fmt, arg)
                    }
                } else {
                    // Python to_char 对偶（#144 batch7）：Oracle 掩码修饰符
                    // fm/fx 剥离、'9'→'#'；Java DecimalFormat 整数部分要求
                    // '#'（可选位）先于 '0'（必填位），Oracle 常见 0…0#
                    // 逆序（'fm0000000009'→'000000000#'）会 MalformedPattern，
                    // 需重排为 '#000000000'。NEXTVAL/CURRVAL 等桩值渲染为
                    // `null`，DecimalFormat.format(null) 抛 NFE——以
                    // BigDecimal.ZERO 兜底。
                    let mut num_fmt =
                        fmt_clean.replace("fm", "").replace("fx", "").replace(",", "").replace("9", "#");
                    if let Some(dot) = num_fmt.find('.') {
                        let (int_part, frac_part) = num_fmt.split_at(dot);
                        let frac = &frac_part[1..];
                        if int_part.contains('#')
                            && int_part.contains('0')
                            && int_part.chars().all(|c| c == '#' || c == '0')
                        {
                            num_fmt = format!(
                                "{}{}.{}",
                                "#".repeat(int_part.chars().filter(|&c| c == '#').count()),
                                "0".repeat(int_part.chars().filter(|&c| c == '0').count()),
                                frac
                            );
                        }
                    } else if num_fmt.contains('#')
                        && num_fmt.contains('0')
                        && num_fmt.chars().all(|c| c == '#' || c == '0')
                    {
                        num_fmt = format!(
                            "{}{}",
                            "#".repeat(num_fmt.chars().filter(|&c| c == '#').count()),
                            "0".repeat(num_fmt.chars().filter(|&c| c == '0').count())
                        );
                    }
                    let fmt_arg = if arg.trim() == "null"
                        || ["NEXTVAL", "CURRVAL", "TODO", "UNSUPPORTED"]
                            .iter()
                            .any(|k| arg.contains(*k))
                    {
                        "java.math.BigDecimal.ZERO".to_string()
                    } else {
                        arg.to_string()
                    };
                    format!("new java.text.DecimalFormat(\"{}\").format({})", num_fmt, fmt_arg)
                }
            } else {
                format!("String.valueOf({})", jargs.first().map(|s| s.as_str()).unwrap_or("null"))
            }
        }
        // Parity with the Python engine: NULLIF yields NULL on equality —
        // the old `? 1 :` dummy was ill-typed against boxed operands and
        // produced wrong results in numeric contexts.
        "NULLIF" if jargs.len() >= 2 => format!("(java.util.Objects.equals({}, {}) ? null : {})", jargs[0], jargs[1], jargs[0]),
        // array_length/array_upper → boxed Integer-or-NULL (SQL semantics:
        // NULL array → NULL). Optional keeps the arg single-evaluated and
        // null-safe; downstream COALESCE/ternary need a boxed operand.
        "ARRAY_LENGTH" | "ARRAY_UPPER" => format!(
            "java.util.Optional.ofNullable({}).map(__l -> __l instanceof java.util.Collection ? ((java.util.Collection<?>) __l).size() : null).orElse(null)",
            jargs.first().map(|s| s.as_str()).unwrap_or("null")
        ),
        // array_position(arr, elem) → 1-based index or NULL. Optional keeps
        // both args single-evaluated and propagates NULL for missing keys.
        "ARRAY_POSITION" if jargs.len() >= 2 => format!(
            "java.util.Optional.ofNullable({}).map(__l -> __l instanceof java.util.List ? ((java.util.List<?>) __l).indexOf({}) : -1).filter(__i -> __i >= 0).map(__i -> __i + 1).orElse(null)",
            jargs[0], jargs[1]
        ),
        "ARRAY_APPEND" if jargs.len() >= 2 => format!("_appendList({}, {})", jargs[0], jargs[1]),
        "ARRAY_APPEND" => jargs.first().map(|s| s.as_str()).unwrap_or("null").to_string(),
        "ARRAY_TO_STRING" if jargs.len() >= 2 => {
            let delim = &jargs[1];
            let delim_expr = if delim.starts_with('"') || delim.starts_with('\'') { delim.clone() } else { format!("String.valueOf({})", delim) };
            format!("({}).stream().map(Object::toString).collect(java.util.stream.Collectors.joining({}))", jargs[0], delim_expr)
        }
        "NEXTVAL" if !jargs.is_empty() => format!("this.nextval({})", jargs.join(", ")),
        "NEXTVAL" => "null".into(),
        "CURRVAL" if !jargs.is_empty() => format!("this.currval({})", jargs.join(", ")),
        "CURRVAL" => "null".into(),
        "ADD_MONTHS" if jargs.len() >= 2 => format!("{}.plusMonths(Long.parseLong(String.valueOf({})))", local_date_arg(&jargs[0], proc), jargs[1]),
        "LAST_DAY" => {
            let d = local_date_arg(jargs.first().map(|s| s.as_str()).unwrap_or("null"), proc);
            format!("{}.withDayOfMonth({}.lengthOfMonth())", d, d)
        }
        "NEXT_DAY" if !jargs.is_empty() => format!("{}.plusWeeks(1)", local_date_arg(&jargs[0], proc)),
        "NEXT_DAY" => "null".into(),
        "EXTRACT" => "/* EXTRACT */ 0".into(),
        "AGE" if jargs.len() >= 2 => format!("java.time.Period.between(new java.sql.Date(((java.sql.Timestamp){}).getTime()).toLocalDate(), new java.sql.Date(((java.sql.Timestamp){}).getTime()).toLocalDate())", jargs[1], jargs[0]),
        "AGE" if jargs.len() == 1 => format!("java.time.Period.between(new java.sql.Date(((java.sql.Timestamp){}).getTime()).toLocalDate(), java.time.LocalDate.now())", jargs[0]),
        "DATE_TRUNC" if jargs.len() >= 2 => {
            // java.sql.Date.toInstant() throws UnsupportedOperationException —
            // wrap Date-typed args in a Timestamp before calling .toInstant().
            let ts_arg = {
                let a = jargs[1].trim();
                if a.starts_with("new java.sql.Date")
                    || a.starts_with("java.sql.Date.valueOf")
                    || resolve_var_java_type(a, proc)
                        .map(|t| t.contains("java.sql.Date") && !t.contains("Timestamp"))
                        .unwrap_or(false)
                {
                    format!("new java.sql.Timestamp({}.getTime())", a)
                } else {
                    jargs[1].clone()
                }
            };
            let unit_raw = jargs[0].trim_matches('"').trim_matches('\'').to_lowercase();
            let chrono_unit = match unit_raw.as_str() {
                "microsecond" | "microseconds" => "java.time.temporal.ChronoUnit.MICROS",
                "millisecond" | "milliseconds" => "java.time.temporal.ChronoUnit.MILLIS",
                "second" | "seconds" => "java.time.temporal.ChronoUnit.SECONDS",
                "minute" | "minutes" => "java.time.temporal.ChronoUnit.MINUTES",
                "hour" | "hours" => "java.time.temporal.ChronoUnit.HOURS",
                "day" | "days" => "java.time.temporal.ChronoUnit.DAYS",
                "week" | "weeks" => "java.time.temporal.ChronoUnit.WEEKS",
                "month" | "months" => "java.time.temporal.ChronoUnit.MONTHS",
                "quarter" => "java.time.temporal.ChronoUnit.MONTHS",
                "year" | "years" => "java.time.temporal.ChronoUnit.YEARS",
                _ => "java.time.temporal.ChronoUnit.DAYS",
            };
            if unit_raw == "quarter" {
                format!("java.sql.Timestamp.valueOf(java.time.LocalDateTime.ofInstant({}.toInstant(), java.time.ZoneId.systemDefault()).truncatedTo(java.time.temporal.ChronoUnit.DAYS).withMonth(((java.time.LocalDateTime.ofInstant({}.toInstant(), java.time.ZoneId.systemDefault()).getMonthValue() - 1) / 3) * 3 + 1).withDayOfMonth(1))", ts_arg, ts_arg)
            } else if chrono_unit.contains("MONTHS") {
                // LocalDateTime.truncatedTo only accepts time units; date units
                // need withDayOfMonth(1) + truncate to DAYS.
                format!("java.sql.Timestamp.valueOf(java.time.LocalDateTime.ofInstant({}.toInstant(), java.time.ZoneId.systemDefault()).withDayOfMonth(1).truncatedTo(java.time.temporal.ChronoUnit.DAYS))", ts_arg)
            } else if chrono_unit.contains("YEARS") {
                format!("java.sql.Timestamp.valueOf(java.time.LocalDateTime.ofInstant({}.toInstant(), java.time.ZoneId.systemDefault()).withDayOfYear(1).truncatedTo(java.time.temporal.ChronoUnit.DAYS))", ts_arg)
            } else if chrono_unit.contains("WEEKS") {
                format!("java.sql.Timestamp.valueOf(java.time.LocalDateTime.ofInstant({}.toInstant(), java.time.ZoneId.systemDefault()).with(java.time.DayOfWeek.MONDAY).truncatedTo(java.time.temporal.ChronoUnit.DAYS))", ts_arg)
            } else {
                format!("java.sql.Timestamp.valueOf(java.time.LocalDateTime.ofInstant({}.toInstant(), java.time.ZoneId.systemDefault()).truncatedTo({}))", ts_arg, chrono_unit)
            }
        }
        "MONTHS_BETWEEN" if jargs.len() >= 2 => format!("java.time.Period.between(new java.sql.Date(((java.sql.Timestamp){}).getTime()).toLocalDate(), new java.sql.Date(((java.sql.Timestamp){}).getTime()).toLocalDate()).toTotalMonths()", jargs[1], jargs[0]),
        "TO_TIMESTAMP" | "MAKE_DATE" | "MAKE_TIMESTAMP" => format!("/* {} */ null", upper),
         "ROW_NUMBER" | "RANK" | "DENSE_RANK" | "COUNT" | "SUM" | "AVG" | "MIN" | "MAX" => format!("/* aggregate:{} */ 0", upper),
        "BIT_AND" | "BIT_OR" | "BIT_XOR" => format!("/* {} */ 0", upper),
        "GET_BIT" => "/* GET_BIT */ 0".into(),
        "SET_BIT" => "/* SET_BIT */".into(),
        "DECODE" if jargs.len() >= 3 => {
            let expr = &jargs[0];
            let has_default = (jargs.len() - 1) % 2 == 1;
            let default = if has_default { jargs.last().unwrap().clone() } else { "null".into() };
            let mut result = default;
            let mut i: i32 = if has_default { (jargs.len() - 3) as i32 } else { (jargs.len() - 2) as i32 };
            while i >= 1 {
                result = format!("(java.util.Objects.equals({}, {}) ? {} : {})", expr, jargs[i as usize], jargs[(i + 1) as usize], result);
                i -= 2;
            }
            result
        }
        "ENCODE" if jargs.len() >= 2 => {
            let fmt = jargs[1].trim_matches('"').trim_matches('\'').to_lowercase();
            if fmt == "base64" {
                let arg0 = &jargs[0];
                let arg0_expr = if arg0.starts_with('"') || arg0.starts_with('\'') { arg0.clone() } else { format!("String.valueOf({})", arg0) };
                format!("java.util.Base64.getEncoder().encodeToString({}.getBytes())", arg0_expr)
            } else {
                format!("/* TODO: encode({}, {}) */ null", jargs[0], jargs[1])
            }
        }
        "ENCODE" => "/* ENCODE */ null".to_string(),
        "TRANSLATE" if jargs.len() >= 3 => {
            let s = &jargs[0];
            let from_chars = &jargs[1];
            let to_chars = &jargs[2];
            let fc = if from_chars.starts_with('"') || from_chars.starts_with('\'') { from_chars.clone() } else { format!("String.valueOf({})", from_chars) };
            let tc = if to_chars.starts_with('"') || to_chars.starts_with('\'') { to_chars.clone() } else { format!("String.valueOf({})", to_chars) };
            format!("String.valueOf({}).chars().mapToObj(c -> {{ int idx = {}.indexOf(c); return idx >= 0 && idx < {}.length() ? String.valueOf({}.charAt(idx)) : String.valueOf((char) c); }}).collect(java.util.stream.Collectors.joining())", s, fc, tc, tc)
        }
        "TO_HEX" if !jargs.is_empty() => format!("Long.toHexString({}).toUpperCase()", jargs[0]),
        "TO_DATE" if jargs.len() >= 2 => {
            let fmt_raw = jargs[1].trim_matches('"').trim_matches('\'').to_lowercase();
            let date_expr = if fmt_raw == "yyyy-mm-dd" {
                // #96: month/day may be single-digit ("2026-5-01") from manual
                // string concat — accept lenient single-digit forms too.
                // #128: temporal args bypass String.valueOf→parse entirely.
                local_date_arg_fmt(&jargs[0], "[yyyy-MM-dd][yyyyMMdd][yyyy-M-d]", proc)
            } else {
                let java_fmt = fmt_raw
                    .replace("mm", "MM").replace("mon", "MMM").replace("month", "MMMM")
                    .replace("dy", "EEE").replace("day", "EEEE")
                    .replace("hh24", "HH").replace("hh12", "hh").replace("hh", "HH")
                    .replace("mi", "mm")
                    .replace("ff3", "SSS").replace("ms", "SSS");
                local_date_arg_fmt(&jargs[0], &format!("[{}][yyyy-MM-dd]", java_fmt), proc)
            };
            format!("java.sql.Date.valueOf({})", date_expr)
        }
        "TO_DATE" => format!("java.sql.Date.valueOf(String.valueOf({}))", jargs.first().map(|s| s.as_str()).unwrap_or("null")),
        "MD5" => {
            let arg = jargs.first().map(|s| {
                if s.starts_with('"') || s.starts_with('\'') { s.clone() }
                else { format!("String.valueOf({})", s) }
            }).unwrap_or_else(|| "\"\"".to_string());
            format!("this._md5({})", arg)
        }
        "SHA224" | "SHA256" | "SHA384" | "SHA512" => format!("/* {} */ null", upper),
        "HMAC_MD5" | "HMAC_SHA1" | "HMAC_SHA256" => format!("/* {} */ null", upper),
        "PG_SLEEP" => "/* PG_SLEEP */".into(),
        "SET_CONFIG" => "/* SET_CONFIG */ null".into(),
        "CURRENT_SETTING" => "/* CURRENT_SETTING */ null".into(),
        "PG_BACKEND_PID" => "Thread.currentThread().getId()".into(),
        "LISTAGG" | "STRING_AGG" => format!("/* {} */ null", upper),
        "REGEXP_REPLACE" if jargs.len() >= 3 => format!("{}.replaceAll({}, {})", jargs[0], jargs[1], jargs[2]),
        "LEFT" if jargs.len() >= 2 => format!("{}.substring(0, Math.min({}.length(), {}))", jargs[0], jargs[0], jargs[1]),
        "RIGHT" if jargs.len() >= 2 => format!("{}.substring(Math.max(0, {}.length() - {}))", jargs[0], jargs[0], jargs[1]),
        "LPAD" => {
            match jargs.len() {
                0 | 1 => jargs.first().map(|s| s.as_str()).unwrap_or("\"\"").to_string(),
                2 => format!("String.format(\"%\" + ({}) + \"s\", {})", jargs[1], jargs[0]),
                _ => {
                    // Pad arg may be a numeric literal (`lpad(x,4,0)` — Oracle
                    // implicitly converts); String.replace needs CharSequence.
                    let pad = jargs[2].trim();
                    let pad_expr = if pad.starts_with('"')
                        || pad.starts_with('\'')
                        || pad.contains("String.valueOf")
                        || pad == "null"
                    {
                        pad.to_string()
                    } else {
                        format!("String.valueOf({})", pad)
                    };
                    format!("String.format(\"%\" + ({}) + \"s\", {}).replace(\" \", {})", jargs[1], jargs[0], pad_expr)
                }
            }
        }
        "RPAD" => {
            match jargs.len() {
                0 | 1 => jargs.first().map(|s| s.as_str()).unwrap_or("\"\"").to_string(),
                2 => format!("String.format(\"%-\" + ({}) + \"s\", {})", jargs[1], jargs[0]),
                _ => {
                    let pad = jargs[2].trim();
                    let pad_expr = if pad.starts_with('"')
                        || pad.starts_with('\'')
                        || pad.contains("String.valueOf")
                        || pad == "null"
                    {
                        pad.to_string()
                    } else {
                        format!("String.valueOf({})", pad)
                    };
                    format!("String.format(\"%-\" + ({}) + \"s\", {}).replace(\" \", {})", jargs[1], jargs[0], pad_expr)
                }
            }
        }
        "LTRIM" => {
            match jargs.len() {
                0 => "\"\"".to_string(),
                1 if jargs[0].trim() == "null" => "null".to_string(),
                1 => format!("{}.replaceAll(\"^\\\\s+\", \"\")", jargs[0]),
                _ if jargs[0].trim() == "null" => "null".to_string(),
                _ => format!("{}.replaceAll(\"^\" + {} + \"+\", \"\")", jargs[0], jargs[1]),
            }
        }
        "RTRIM" => {
            match jargs.len() {
                0 => "\"\"".to_string(),
                1 if jargs[0].trim() == "null" => "null".to_string(),
                1 => format!("{}.replaceAll(\"\\\\s+$\", \"\")", jargs[0]),
                _ if jargs[0].trim() == "null" => "null".to_string(),
                _ => format!("{}.replaceAll(\"\" + {} + \"+$\", \"\")", jargs[0], jargs[1]),
            }
        }
        "REPEAT" if jargs.len() >= 2 => {
            if jargs[0].trim() == "null" { "null".into() } else { format!("{}.repeat({})", jargs[0], jargs[1]) }
        }
        "REVERSE" => {
            let a = jargs.first().map(|s| s.as_str()).unwrap_or("null");
            // `new StringBuilder(null)` is an ambiguous ctor call AND NPEs —
            // SQL NULL propagates instead.
            if a.trim() == "null" { "null".into() } else { format!("new StringBuilder({}).reverse().toString()", a) }
        }
        "CONCAT" | "CONCAT_WS" if !jargs.is_empty() => {
            let inner = jargs.join(").concat(String.valueOf(");
            let needs_close = inner.matches('(').count() as isize - inner.matches(')').count() as isize;
            format!("String.valueOf({}{})", inner, ")".repeat(needs_close.max(0) as usize))
        }
        "FORMAT" => format!("String.format({})", jargs.join(", ")),
        "PG_TABLE_IS_VISIBLE" | "HAS_SCHEMA_PRIVILEGE" | "HAS_TABLE_PRIVILEGE" => "true".into(),
        "VERSION" => "\"PostgreSQL/compatible\"".into(),
        "INET_CLIENT_ADDR" | "INET_SERVER_ADDR" => "null".into(),
        "TXID_CURRENT" => "Thread.currentThread().getId()".into(),
        "SYSDATE" | "CURRENT_TIMESTAMP" | "NOW" | "SYSTIMESTAMP" | "LOCALTIMESTAMP" => "new java.sql.Timestamp(System.currentTimeMillis())".into(),
        "CURRENT_DATE" => "new java.sql.Date(System.currentTimeMillis())".into(),
        // `_chr` preserves NULL and accepts boxed numerics — a bare
        // `(char)(expr)` neither compiles on Integer-typed null-ternaries
        // (unbox+narrow is not a legal cast) nor propagates NULL (issue
        // #192 round 3).
        "CHR" if !jargs.is_empty() => {
            if jargs[0].trim() == "null" { "null".into() } else { format!("_chr({})", jargs[0]) }
        }
        "ASCII" if !jargs.is_empty() => {
            if jargs[0].trim() == "null" { "null".into() } else { format!("(int){}.charAt(0)", jargs[0]) }
        }
        "TO_NUMBER" => {
            let arg = jargs.first().map(|s| s.as_str()).unwrap_or("\"0\"");
            // Issue #57: TO_NUMBER('') should produce BigDecimal.ZERO, not new BigDecimal("")
            if arg == "\"\"" || arg == "''" {
                "java.math.BigDecimal.ZERO".to_string()
            } else if is_bigdecimal_var(arg, proc) || arg.starts_with("new java.math.BigDecimal") {
                // Already BigDecimal — `new BigDecimal(BigDecimal)` has no ctor.
                arg.to_string()
            } else {
                format!("new java.math.BigDecimal({})", arg)
            }
        },
        "INSTR" if jargs.len() >= 3 => {
            let s = if jargs[0].starts_with('"') || jargs[0].starts_with('\'') { jargs[0].clone() } else { format!("String.valueOf({})", jargs[0]) };
            let sub = if jargs[1].starts_with('"') || jargs[1].starts_with('\'') { jargs[1].clone() } else { format!("String.valueOf({})", jargs[1]) };
            let start = &jargs[2];
            let start_cast = substr_index_cast(start, proc);
            format!("{}.indexOf({}, Math.max(0, {} - 1)) + 1", s, sub, start_cast)
        }
        "INSTR" if jargs.len() >= 2 => {
            let s = if jargs[0].starts_with('"') || jargs[0].starts_with('\'') { jargs[0].clone() } else { format!("String.valueOf({})", jargs[0]) };
            let sub = if jargs[1].starts_with('"') || jargs[1].starts_with('\'') { jargs[1].clone() } else { format!("String.valueOf({})", jargs[1]) };
            format!("{}.indexOf({}) + 1", s, sub)
        }
        "TRUNC" if !jargs.is_empty() => {
            let a = parse_string_math_arg(&jargs[0], proc);
            let body = format!("(int) Math.floor((double)({}))", a);
            // `(double)` unboxes a null-ternary arg → NPE; TRUNC's int
            // result can't hold NULL, so degrade to 0 (issue #192 r3).
            if expr_may_be_null_java(&a, proc) {
                format!("(java.util.Objects.isNull({}) ? 0 : {})", a, body)
            } else {
                body
            }
        }
        "JSONB_ARRAY_LENGTH" => format!("this.jsonbArrayLength({})", jargs.join(", ")),
        "JSONB_BUILD_OBJECT" => {
            let coerced: Vec<String> = jargs.iter().enumerate().map(|(i, a)| {
                if i % 2 == 0 { format!("String.valueOf({})", a) } else { a.clone() }
            }).collect();
            format!("this.jsonbBuildObject({})", coerced.join(", "))
        }
        "STRING_TO_ARRAY" | "REGEXP_SPLIT_TO_ARRAY" => {
            if jargs.len() >= 2 {
                format!("java.util.Arrays.asList(String.valueOf({}).split(String.valueOf({})))", jargs[0], jargs[1])
            } else {
                "java.util.Collections.emptyList()".into()
            }
        }
        "STRING_SPLIT" => {
            if jargs.len() >= 2 {
                format!("java.util.Arrays.asList(String.valueOf({}).split(java.util.regex.Pattern.quote(String.valueOf({}))))", jargs[0], jargs[1])
            } else {
                "java.util.Collections.emptyList()".into()
            }
        }
        _ => {
            // Issue #136-E: `t_num_table()` is a collection-type constructor
            // (`TYPE t IS TABLE OF NUMBER` → `List<Long>`), not a function —
            // emit an empty typed list instead of the unresolved-fn marker.
            if jargs.is_empty() {
                if let Some(ct) = crate::extract::find_custom_type(&proc.custom_types, name) {
                    if ct.is_collection() {
                        let elem = ct.elem_java_type.clone().unwrap_or_else(|| "Object".into());
                        return format!("new java.util.ArrayList<{}>()", elem);
                    }
                }
            }
            let name_parts: Vec<&str> = name.split('.').collect();
            let mut ambig_candidates: Vec<String> = Vec::new();
            let mut ambig_note: Option<Vec<String>> = None;
            let (method, is_self_call, cross_pkg_svc, target_params): (
                String,
                bool,
                String,
                Option<Vec<crate::types::Parameter>>,
            ) = if name_parts.len() >= 2 {
                let pkg_hint = if name_parts.len() >= 3 {
                    name_parts[name_parts.len() - 2]
                } else {
                    name_parts[0]
                };
                let func_name = name_parts[name_parts.len() - 1];
                let pkg_lower = proc.package.to_lowercase();
                let hint_lower = pkg_hint.to_lowercase().replace("_", "");
                let pkg_no_prefix = pkg_lower.trim_start_matches("pkg_").replace("_", "");
                // Oracle/GaussDB-supplied API packages (DBE_XMLDOM.*, DBMS_*,
                // UTL_*, ...) are never same-package methods — check BEFORE the
                // self-call match, whose `ends_with` suffix test would otherwise
                // claim `dbexmldom` for a package named `pkg_xmldom` (issue #136).
                // The underscore-anchored prefixes keep user packages like
                // `DBEMP` safe; the explicit list keeps covering underscore-free
                // spellings (DBMSOUTPUT, UTLFILE, ...).
                let hint_upper = pkg_hint.to_uppercase();
                let is_builtin_pkg = ["DBE_", "DBMS_", "UTL_", "CTX_", "ORD_", "APEX_", "WWV_", "DBS_"]
                    .iter()
                    .any(|p| hint_upper.starts_with(p))
                    || ["dbescheduler", "dbmsoutput", "dbmsrandom", "dbmslob", "dbeoutput", "utlfile", "dbmssql", "dbmsjob", "dbexmldom"]
                        .iter()
                        .any(|sp| hint_lower.starts_with(sp));
                if is_builtin_pkg {
                    (crate::naming::java_method_name(func_name), false, String::new(), None)
                } else if hint_lower == pkg_lower || hint_lower == pkg_no_prefix || hint_lower.ends_with(&pkg_no_prefix) {
                    (crate::naming::java_method_name(func_name), true, String::new(), None)
                } else {
                    let method_name = crate::naming::java_method_name(func_name);
                    // Qualified calls (pkg.func / schema.pkg.func) must resolve against the
                    // global registry: emitting `{pkg}Service.m(...)` for a package that is
                    // not among the sources produces a call to a service that is never
                    // generated nor injected — uncompilable Java. Only emit the call when a
                    // registry entry matches the package hint; otherwise fall through to the
                    // TOBEFIX unresolved marker (same as the unqualified path).
                    let mut pkg_matches: Vec<&GlobalFnEntry> = proc
                        .all_proc_params
                        .get(&method_name)
                        .map(|candidates| {
                            candidates
                                .iter()
                                .filter(|e| {
                                    let e_pkg_lower = e.package.to_lowercase();
                                    let e_pkg_no_prefix =
                                        e_pkg_lower.trim_start_matches("pkg_").replace("_", "");
                                    hint_lower == e_pkg_lower.replace("_", "")
                                        || hint_lower == e_pkg_no_prefix
                                        || hint_lower.ends_with(&e_pkg_no_prefix)
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    // Same determinism requirement as the unqualified path
                    // (review #129 P0-2): HashMap iteration order must not
                    // leak into generated code.
                    pkg_matches.sort_by(|a, b| {
                        (&a.package, &a.svc_var)
                            .cmp(&(&b.package, &b.svc_var))
                            .then_with(|| {
                                let pa = a.params.iter().map(|p| p.java_type.as_str()).collect::<Vec<_>>().join(",");
                                let pb = b.params.iter().map(|p| p.java_type.as_str()).collect::<Vec<_>>().join(",");
                                pa.cmp(&pb)
                            })
                            .then_with(|| a.return_type.cmp(&b.return_type))
                    });
                    if pkg_matches.is_empty() {
                        (String::new(), false, String::new(), None)
                    } else {
                        let svc_var = pkg_matches[0].svc_var.clone();
                        let arity_matches: Vec<&&GlobalFnEntry> = pkg_matches
                            .iter()
                            .filter(|e| e.params.len() == jargs.len())
                            .collect();
                        // Only trust a unique (pkg + arity) match for arg coercion;
                        // ambiguous/absent arity matches still emit the call without
                        // coercion (same as the previous unconditional behaviour).
                        // Issue #136-G: when no exact-arity candidate exists, fall
                        // back to the smallest arity >= jargs so DEFAULT parameters
                        // can be padded (emit_cross_pkg_call appends them).
                        let target_params = if arity_matches.len() == 1 {
                            Some(arity_matches[0].params.clone())
                        } else if arity_matches.is_empty() {
                            pkg_matches
                                .iter()
                                .filter(|e| e.params.len() > jargs.len())
                                .min_by_key(|e| e.params.len())
                                .map(|e| e.params.clone())
                        } else {
                            None
                        };
                        // Issue #136 batch-4: when every candidate is NARROWER
                        // than the call site there is no signature to pad
                        // into — emitting anyway produces "required N found
                        // M" (over-padding). Degrade to the unresolved marker
                        // instead of a broken call.
                        if arity_matches.is_empty() && target_params.is_none() {
                            (String::new(), false, String::new(), None)
                        } else {
                            (method_name, false, svc_var, target_params)
                        }
                    }
                }
            } else if name_parts.len() == 1 {
                let method_name = crate::naming::java_method_name(name_parts[0]);
                if proc.package_proc_params.contains_key(&method_name) {
                    (method_name, true, String::new(), None)
                } else if let Some(candidates) = proc.all_proc_params.get(&method_name) {
                    let proc_pkg_lower = proc.package.to_lowercase();
                    // P0-2 (review #129): candidate order comes from HashMap
                    // iteration in pipeline.rs and is non-deterministic across
                    // processes — sort by (package, svc_var, signature) so the
                    // identical-signature pick and the TOBEFIX candidate list
                    // are reproducible.
                    let mut cross: Vec<&GlobalFnEntry> = candidates
                        .iter()
                        .filter(|e| e.package.to_lowercase() != proc_pkg_lower)
                        // Issue #136-G: strict arity equality first; when no
                        // exact match exists, relax to the smallest arity
                        // >= jargs.len() so DEFAULT parameters can be padded
                        // (emit_cross_pkg_call appends default_padding_for_param).
                        .filter(|e| e.params.len() == jargs.len())
                        .collect();
                    if cross.is_empty() {
                        let mut ge: Vec<&GlobalFnEntry> = candidates
                            .iter()
                            .filter(|e| e.package.to_lowercase() != proc_pkg_lower)
                            .filter(|e| e.params.len() >= jargs.len())
                            .collect();
                        if let Some(min_len) = ge.iter().map(|e| e.params.len()).min() {
                            ge.retain(|e| e.params.len() == min_len);
                            cross = ge;
                        }
                    }
                    cross.sort_by(|a, b| {
                        (&a.package, &a.svc_var)
                            .cmp(&(&b.package, &b.svc_var))
                            .then_with(|| {
                                let pa = a.params.iter().map(|p| p.java_type.as_str()).collect::<Vec<_>>().join(",");
                                let pb = b.params.iter().map(|p| p.java_type.as_str()).collect::<Vec<_>>().join(",");
                                pa.cmp(&pb)
                            })
                            .then_with(|| a.return_type.cmp(&b.return_type))
                    });
                    match cross.len() {
                        1 => (method_name, false, cross[0].svc_var.clone(), Some(cross[0].params.clone())),
                        0 => (String::new(), false, String::new(), None),
                        _ => {
                            // Issue #127: multiple cross-package candidates.
                            // When every candidate has an identical signature
                            // (param java types + return type), the call is
                            // compilable and semantically equivalent (e.g. a
                            // schema-level wrapper delegating to the package
                            // impl) — pick the first and annotate the choice.
                            // Differing signatures stay TOBEFIX, but the
                            // marker now carries each candidate's signature.
                            let sig_of = |e: &GlobalFnEntry| -> String {
                                let params = e
                                    .params
                                    .iter()
                                    .map(|p| p.java_type.as_str())
                                    .collect::<Vec<_>>()
                                    .join(",");
                                format!("({})=>{}", params, e.return_type.as_deref().unwrap_or("?"))
                            };
                            let first_sig = sig_of(cross[0]);
                            if cross.iter().all(|e| sig_of(e) == first_sig) {
                                ambig_note = Some(cross.iter().map(|e| e.svc_var.clone()).collect());
                                (method_name, false, cross[0].svc_var.clone(), Some(cross[0].params.clone()))
                            } else {
                                ambig_candidates =
                                    cross.iter().map(|e| format!("{}{}", e.svc_var, sig_of(e))).collect();
                                (String::new(), false, String::new(), None)
                            }
                        }
                    }
                } else {
                    (String::new(), false, String::new(), None)
                }
            } else {
                (String::new(), false, String::new(), None)
            };

            if is_self_call {
                let target_params = proc.package_proc_params.get(&method)
                    .and_then(|overloads| {
                        overloads.iter().find(|params| params.len() == jargs.len())
                            .or_else(|| {
                                overloads.iter()
                                    .filter(|params| params.len() >= jargs.len())
                                    .min_by_key(|params| params.len())
                            })
                    });
                let coerced_args: Vec<String> = if let Some(target_params) = target_params {
                    let mut out = Vec::new();
                    for (i, param) in target_params.iter().enumerate() {
                        // Refcursor OUT params have no Java signature slot —
                        // skip the param AND its positional call-site arg.
                        if param.dropped_from_signature() {
                            continue;
                        }
                        if i < jargs.len() {
                            let arg = &jargs[i];
                            if param.is_out() {
                                out.push(promote_or_pass_through_arg(arg, &param.java_type, proc));
                            } else {
                                // Issue #136-C: dereference the caller's own OUT
                                // wrapper before coercing into an IN parameter.
                                out.push(coerce_arg_to_type(&unwrap_out_arg(arg, proc), &param.java_type, proc));
                            }
                        } else {
                            out.push(default_padding_for_param(param));
                        }
                    }
                    for a in jargs.iter().skip(target_params.len()) {
                        out.push(a.clone());
                    }
                    out
                } else {
                    jargs
                };
                return format!("this.{}({})", method, coerced_args.join(", "));
            }
            if !cross_pkg_svc.is_empty() && !method.is_empty() {
                let call = emit_cross_pkg_call(&cross_pkg_svc, &method, jargs, target_params.as_deref(), proc);
                if let Some(alts) = &ambig_note {
                    let others: Vec<&str> =
                        alts.iter().map(|s| s.as_str()).filter(|s| *s != cross_pkg_svc).collect();
                    if !others.is_empty() {
                        return format!(
                            "/* ambiguous: chose {} over [{}] */ {}",
                            cross_pkg_svc,
                            others.join(", "),
                            call
                        );
                    }
                }
                return call;
            }
            let func_short = name_parts.last().unwrap_or(&name);
            let pkg_hint = if name_parts.len() >= 2 { name_parts[0] } else { "?" };
            let ambig_suffix = if ambig_candidates.is_empty() {
                String::new()
            } else {
                format!(", candidates=[{}]", ambig_candidates.join(", "))
            };
            // PL/SQL 类型构造器调用（`varchar_table()`、`map_object.map_object()`）
            // 命中已注册 custom type 时给类型保真空集合而非 null——
            // record→HashMap、collection→ArrayList（与 analyze.rs 局部变量
            // 类型约定一致），否则 `(Map)(Object) oTable` / `.get().add()`
            // 下游使用点 NPE/CCE（fncSplitClob 族）。
            if jargs.is_empty() {
                if let Some(ct) = crate::extract::find_custom_type(&proc.custom_types, func_short)
                    .or_else(|| crate::extract::find_custom_type(&proc.custom_types, func_short.to_lowercase().as_str()))
                {
                    let empty = if ct.is_record {
                        "new java.util.HashMap<>()"
                    } else {
                        "new java.util.ArrayList<>()"
                    };
                    return format!(
                        "/* TOBEFIX: type ctor {}() - caller={}:{} */ {}",
                        flatten_comment(func_short),
                        flatten_comment(&proc.source_file),
                        flatten_comment(&proc.proc_name),
                        empty,
                    );
                }
            }
            // Issue #153: an unresolved function used to degrade to `null`,
            // silently dropping the call's semantics (map_object() /
            // fnc_get_sys_data_source() 类). Emit a call to the per-service
            // `fluxgaussUnresolvedFn` helper instead — it throws
            // UnsupportedOperationException with the function name and
            // source line at runtime. The generic <T> return keeps every
            // expression position (Object/String/Map/primitive-unbox)
            // compilable; the TOBEFIX comment is preserved for the report
            // scanner and human triage.
            format!(
                "/* TOBEFIX: unresolved fn {}({}) - pkg={}, caller={}:{}{} */ fluxgaussUnresolvedFn({}, {}, {})",
                flatten_comment(func_short),
                flatten_comment(&jargs.join(", ")),
                flatten_comment(pkg_hint),
                flatten_comment(&proc.source_file),
                flatten_comment(&proc.proc_name),
                ambig_suffix,
                java_string_literal(&flatten_comment(func_short)),
                java_string_literal(&flatten_comment(&proc.proc_name)),
                proc.source_start_line,
            )
        }
    }
}

/// 3-arg SUBSTR body: `len <= 0 → NULL` else substring. When the raw
/// start/len args can hold SQL NULL the whole call must yield NULL —
/// guards wrap the RAW exprs because `(int)(long)` casts would unbox a
/// null-ternary before `isNull` ever sees it (issue #192 round 3).
fn substr3_body(s: &str, start_cast: &str, len_cast: &str) -> String {
    format!("(({}) <= 0 ? null : {}.substring(Math.min({}.length(), Math.max(0, {} - 1)), Math.min({}.length(), Math.max(0, {} - 1) + {})))", len_cast, s, s, start_cast, s, start_cast, len_cast)
}

fn substr3_null_guarded(
    s: &str,
    start: &str,
    len: &str,
    start_cast: &str,
    len_cast: &str,
    proc: &ProcedureInfo,
) -> String {
    let body = substr3_body(s, start_cast, len_cast);
    let mut guards = Vec::new();
    if expr_may_be_null_java(start, proc) {
        guards.push(format!("java.util.Objects.isNull({})", start));
    }
    if expr_may_be_null_java(len, proc) {
        guards.push(format!("java.util.Objects.isNull({})", len));
    }
    if guards.is_empty() {
        body
    } else {
        format!("(({}) ? null : ({}))", guards.join(" || "), body)
    }
}

fn special_function_to_java(name: &str, args: &[ogsql_parser::ast::Expr], proc: &ProcedureInfo) -> String {
    let lower = name.to_lowercase();
    match lower.as_str() {
        "substring" | "substr" => {
            let jargs: Vec<String> = args.iter().map(|a| expr_to_java(a, proc)).collect();
            let wrap_s = |s: &str| -> String {
                if s.starts_with('"') || s.starts_with('\'') {
                    s.to_string()
                } else {
                    let needs_parens = s.contains(" + ") || s.contains(" - ") || s.contains(" * ") || s.contains(" / ");
                    if needs_parens {
                        format!("(String.valueOf({}))", s)
                    } else {
                        format!("String.valueOf({})", s)
                    }
                }
            };
            if jargs.len() >= 3 {
                let s = wrap_s(&jargs[0]);
                let start = &jargs[1];
                let len = &jargs[2];
                let start_cast = substr_index_cast(start, proc);
                let len_cast = substr_index_cast(len, proc);
                // Oracle/openGauss: substr(s, start, len<=0) is NULL (verified
                // on the target instance via `is null`), not "".
                substr3_null_guarded(&s, start, len, &start_cast, &len_cast, proc)
            } else if jargs.len() >= 2 {
                let s = wrap_s(&jargs[0]);
                let start = &jargs[1];
                let start_cast = substr_index_cast(start, proc);
                let body = format!("{}.substring(Math.min({}.length(), Math.max(0, {} - 1)))", s, s, start_cast);
                if expr_may_be_null_java(start, proc) {
                    format!("(java.util.Objects.isNull({}) ? null : ({}))", start, body)
                } else {
                    body
                }
            } else {
                jargs.first().cloned().unwrap_or_else(|| "null".into())
            }
        }
        "extract" if args.len() >= 2 => {
            let field = match &args[0] {
                ogsql_parser::ast::Expr::ColumnRef(parts) => parts.join(".").to_lowercase(),
                _ => String::new(),
            };
            let ts_expr = expr_to_java(&args[1], proc);
            match field.as_str() {
                 "year" => format!("java.time.Instant.ofEpochMilli({}.getTime()).atZone(java.time.ZoneId.systemDefault()).toLocalDate().getYear()", ts_expr),
                 "month" => format!("java.time.Instant.ofEpochMilli({}.getTime()).atZone(java.time.ZoneId.systemDefault()).toLocalDate().getMonthValue()", ts_expr),
                 "day" => format!("java.time.Instant.ofEpochMilli({}.getTime()).atZone(java.time.ZoneId.systemDefault()).toLocalDate().getDayOfMonth()", ts_expr),
                 "hour" => format!("java.time.Instant.ofEpochMilli({}.getTime()).atZone(java.time.ZoneId.systemDefault()).toLocalDateTime().getHour()", ts_expr),
                 "minute" => format!("java.time.Instant.ofEpochMilli({}.getTime()).atZone(java.time.ZoneId.systemDefault()).toLocalDateTime().getMinute()", ts_expr),
                 "second" => format!("java.time.Instant.ofEpochMilli({}.getTime()).atZone(java.time.ZoneId.systemDefault()).toLocalDateTime().getSecond()", ts_expr),
                _ => format!("/* EXTRACT({}) */ 0", field),
            }
        }
        "overlay" if args.len() >= 3 => {
            let jargs: Vec<String> = args.iter().map(|a| expr_to_java(a, proc)).collect();
            let s = if jargs[0].starts_with('"') || jargs[0].starts_with('\'') {
                jargs[0].clone()
            } else {
                format!("String.valueOf({})", jargs[0])
            };
            let repl = if jargs[1].starts_with('"') || jargs[1].starts_with('\'') {
                jargs[1].clone()
            } else {
                format!("String.valueOf({})", jargs[1])
            };
            let start = &jargs[2];
            if jargs.len() >= 4 {
                let len = &jargs[3];
                format!(
                    "({}).substring(0, Math.max(0, ({}) - 1)) + {} + ({}).substring(Math.max(0, ({}) - 1 + ({})))",
                    s, start, repl, s, start, len
                )
            } else {
                format!("({}).substring(0, Math.max(0, ({}) - 1)) + {} + ({}).substring(Math.max(0, ({}) - 1 + {}.length()))", s, start, repl, s, start, repl)
            }
        }
        "position" if args.len() >= 2 => {
            let jargs: Vec<String> = args.iter().map(|a| expr_to_java(a, proc)).collect();
            let substr = &jargs[0];
            let s = &jargs[1];
            let substr_expr = if substr.starts_with('"') || substr.starts_with('\'') {
                substr.clone()
            } else {
                format!("String.valueOf({})", substr)
            };
            format!("(String.valueOf({}).indexOf({}) + 1)", s, substr_expr)
        }
        "interval" if args.len() >= 2 => {
            let n_expr = expr_to_java(&args[0], proc);
            let n_clean = n_expr.trim_matches('"').trim_matches('\'').to_string();
            let unit_parts = match &args[1] {
                ogsql_parser::ast::Expr::ColumnRef(parts) => parts.last().cloned().unwrap_or_default().to_lowercase(),
                _ => String::new(),
            };
            match unit_parts.as_str() {
                "hour" | "hours" => format!("java.time.Duration.ofHours((long){}).toMillis()", n_clean),
                "minute" | "minutes" => format!("java.time.Duration.ofMinutes((long){}).toMillis()", n_clean),
                "second" | "seconds" => format!("java.time.Duration.ofSeconds((long){}).toMillis()", n_clean),
                "day" | "days" => format!("java.time.Duration.ofDays((long){}).toMillis()", n_clean),
                "month" | "months" => format!("(long){} * 30L * 24L * 60L * 60L * 1000L", n_clean),
                "year" | "years" => format!("(long){} * 365L * 24L * 60L * 60L * 1000L", n_clean),
                _ => "/* INTERVAL */ 0L".to_string(),
            }
        }
        "trim" if args.len() >= 2 => {
            let jargs: Vec<String> = args.iter().map(|a| expr_to_java(a, proc)).collect();
            let direction = match &args[0] {
                ogsql_parser::ast::Expr::ColumnRef(parts) => parts.join(".").to_uppercase(),
                _ => "BOTH".into(),
            };
            match direction.as_str() {
                "LEADING" => {
                    if jargs.len() >= 3 {
                        let chars = &jargs[1];
                        let s = &jargs[2];
                        let chars_expr = if chars.starts_with('"') || chars.starts_with('\'') {
                            chars.clone()
                        } else {
                            format!("String.valueOf({})", chars)
                        };
                        if chars.trim_matches('"').trim_matches('\'') == " " {
                            format!("String.valueOf({}).replaceAll(\"^\\\\s+\", \"\")", s)
                        } else {
                            format!("String.valueOf({}).replaceAll(\"^\" + java.util.regex.Pattern.quote({}) + \"+\", \"\")", s, chars_expr)
                        }
                    } else {
                        "null".into()
                    }
                }
                "TRAILING" => {
                    if jargs.len() >= 3 {
                        let chars = &jargs[1];
                        let s = &jargs[2];
                        let chars_expr = if chars.starts_with('"') || chars.starts_with('\'') {
                            chars.clone()
                        } else {
                            format!("String.valueOf({})", chars)
                        };
                        if chars.trim_matches('"').trim_matches('\'') == " " {
                            format!("String.valueOf({}).replaceAll(\"\\\\s+$\", \"\")", s)
                        } else {
                            format!(
                                "String.valueOf({}).replaceAll(java.util.regex.Pattern.quote({}) + \"+$\", \"\")",
                                s, chars_expr
                            )
                        }
                    } else {
                        "null".into()
                    }
                }
                _ => {
                    if jargs.len() >= 3 {
                        let chars = &jargs[1];
                        let s = &jargs[2];
                        let chars_expr = if chars.starts_with('"') || chars.starts_with('\'') {
                            chars.clone()
                        } else {
                            format!("String.valueOf({})", chars)
                        };
                        if chars.trim_matches('"').trim_matches('\'') == " " {
                            format!("String.valueOf({}).trim()", s)
                        } else {
                            format!("String.valueOf({}).replaceAll(\"^\" + java.util.regex.Pattern.quote({}) + \"+|\" + java.util.regex.Pattern.quote({}) + \"+$\", \"\")", s, chars_expr, chars_expr)
                        }
                    } else {
                        "null".into()
                    }
                }
            }
        }
        _ => "null".into(),
    }
}

fn like_to_java(
    expr: &ogsql_parser::ast::Expr,
    pattern: &ogsql_parser::ast::Expr,
    negated: bool,
    proc: &ProcedureInfo,
) -> String {
    // Parser produces LIKE(a, AND('x', LIKE(b,'y'))) for `a LIKE 'x' AND b LIKE 'y'`
    if let ogsql_parser::ast::Expr::BinaryOp { left: bop_left, op, right: bop_right } = pattern {
        if op == "AND" {
            let left_java = like_to_java(expr, bop_left, negated, proc);
            let right_java = expr_to_java(bop_right, proc);
            return format!("_and3({}, {})", left_java, right_java);
        }
    }
    let left_raw = expr_to_java(expr, proc);
    // Map/record field reads (`.get(`/`getOrDefault(`) yield Object — String
    // methods (contains/startsWith/endsWith) do not exist on Object.
    let left = if left_raw.contains(".get(") || left_raw.contains("getOrDefault(") {
        format!("String.valueOf({})", left_raw)
    } else {
        left_raw
    };
    let pat_str = match pattern {
        ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String(s)) => Some(s.as_str()),
        _ => None,
    };
    if let Some(pat) = pat_str {
        if pat.starts_with('%')
            && pat.ends_with('%')
            && !pat[1..pat.len() - 1].contains('%')
            && !pat[1..pat.len() - 1].contains('_')
        {
            let inner = &pat[1..pat.len() - 1];
            if negated {
                format!("!{}.contains(\"{}\")", left, inner)
            } else {
                format!("{}.contains(\"{}\")", left, inner)
            }
        } else if pat.ends_with('%') && !pat[..pat.len() - 1].contains('%') && !pat[..pat.len() - 1].contains('_') {
            let prefix = &pat[..pat.len() - 1];
            if negated {
                format!("!{}.startsWith(\"{}\")", left, prefix)
            } else {
                format!("{}.startsWith(\"{}\")", left, prefix)
            }
        } else if pat.starts_with('%') && !pat[1..].contains('%') && !pat[1..].contains('_') {
            let suffix = &pat[1..];
            if negated {
                format!("!{}.endsWith(\"{}\")", left, suffix)
            } else {
                format!("{}.endsWith(\"{}\")", left, suffix)
            }
        } else {
            let regex = pat.replace(".", "\\.").replace("%", ".*").replace("_", ".");
            if negated {
                format!("!{}.matches(\"{}\")", left, regex)
            } else {
                format!("{}.matches(\"{}\")", left, regex)
            }
        }
    } else {
        let pattern_java = expr_to_java(pattern, proc);
        if negated {
            format!("!{}.matches({})", left, pattern_java)
        } else {
            format!("{}.matches({})", left, pattern_java)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoxedNum {
    Long,
    Integer,
    Double,
    Float,
}

/// Boxed numeric type produced by `expr_str`, if it resolves to a boxed
/// numeric local. Method-call suffixes (.longValue() etc.) win over the
/// declared receiver type because they determine the produced Java type.
fn boxed_num_kind(expr_str: &str, proc: &ProcedureInfo) -> Option<BoxedNum> {
    let name = expr_str.trim();
    let lower = name.to_lowercase();
    for (suffix, kind) in [
        (".longvalue()", BoxedNum::Long),
        (".intvalue()", BoxedNum::Integer),
        (".doublevalue()", BoxedNum::Double),
        (".floatvalue()", BoxedNum::Float),
    ] {
        if lower.ends_with(suffix) {
            return Some(kind);
        }
    }
    let kind_of = |ty: &str| match ty {
        "Long" => Some(BoxedNum::Long),
        "Integer" => Some(BoxedNum::Integer),
        "Double" => Some(BoxedNum::Double),
        "Float" => Some(BoxedNum::Float),
        _ => None,
    };
    let base = name.split(['.', '(']).next().unwrap_or(name);
    if let Some(k) = proc.local_vars.get(&base.to_lowercase()).and_then(|t| kind_of(t)) {
        return Some(k);
    }
    let base_lower = base.to_lowercase().replace("_", "");
    for (var_name, var_type) in &proc.local_vars {
        let var_lower = var_name.to_lowercase().replace("_", "");
        if var_lower == base_lower {
            return kind_of(var_type);
        }
    }
    None
}

/// Rewrite an emitted numeric literal so `Objects.equals` against a
/// `kind`-typed boxed value compares equal Java types: Long needs `L`,
/// Float needs `f`, Double needs a decimal point. Returns None when the
/// operand is not a plain numeric literal (or cannot match `kind`).
fn boxed_literal(lit: &str, kind: BoxedNum) -> Option<String> {
    let t = lit.trim();
    let (sign, mut body) = match t.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", t),
    };
    if let Some(last) = body.chars().last() {
        if matches!(last, 'f' | 'F' | 'd' | 'D') {
            body = &body[..body.len() - 1];
        }
    }
    let is_int = !body.is_empty() && body.chars().all(|c| c.is_ascii_digit());
    let is_dec = {
        let mut parts = body.splitn(2, '.');
        match (parts.next(), parts.next()) {
            (Some(a), Some(b)) => {
                !a.is_empty()
                    && !b.is_empty()
                    && a.chars().all(|c| c.is_ascii_digit())
                    && b.chars().all(|c| c.is_ascii_digit())
            }
            _ => false,
        }
    };
    if !is_int && !is_dec {
        return None;
    }
    match kind {
        BoxedNum::Integer => {
            if is_int {
                Some(format!("{}{}", sign, body))
            } else {
                None
            }
        }
        BoxedNum::Long => {
            if is_int {
                Some(format!("{}{}L", sign, body))
            } else {
                None
            }
        }
        BoxedNum::Double => {
            if is_int {
                Some(format!("{}{}.0", sign, body))
            } else {
                Some(format!("{}{}", sign, body))
            }
        }
        BoxedNum::Float => {
            if is_int {
                Some(format!("{}{}.0f", sign, body))
            } else {
                Some(format!("{}{}f", sign, body))
            }
        }
    }
}

// ── Issue #144 batch4a: numeric-vs-String equality ──
// Python `_num_str_equality_fix`/`_num_str_literal_java` parity: when one
// side of `=`/`<>` renders as a numeric value (`.longValue()/.intValue()/
// .doubleValue()` tail, or a record-field read whose name heuristic resolves
// numeric — `_java_type_from_field_name` 对偶) and the other side is a String
// literal or String-typed expression, the String side is re-rendered
// numerically (literal → numeric literal / `Xxx.parseXxx`, ≈ ORA-01722 on
// non-numeric). Without this, `Objects.equals(mapField, "4801040001")`
// compares Long vs String and is always false — diverging from Oracle's
// implicit numeric conversion.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NumStrKind {
    Long,
    Int,
    Double,
}

impl NumStrKind {
    fn parse_fn(self) -> &'static str {
        match self {
            NumStrKind::Long => "Long.parseLong",
            NumStrKind::Int => "Integer.parseInt",
            NumStrKind::Double => "Double.parseDouble",
        }
    }
    fn null_default(self) -> &'static str {
        match self {
            NumStrKind::Long => "0L",
            NumStrKind::Int => "0",
            NumStrKind::Double => "0.0d",
        }
    }
    fn value_fn(self) -> &'static str {
        match self {
            NumStrKind::Long => "longValue",
            NumStrKind::Int => "intValue",
            NumStrKind::Double => "doubleValue",
        }
    }
}

/// Detect a rendered expr ending in `.longValue()/.intValue()/.doubleValue()`,
/// tolerating the `typed_rowtype_field` ternary's extra closing parens.
fn num_str_kind_tail(expr: &str) -> Option<NumStrKind> {
    let t = expr.trim();
    for (suffix, kind) in
        [(".longValue()", NumStrKind::Long), (".intValue()", NumStrKind::Int), (".doubleValue()", NumStrKind::Double)]
    {
        let mut rest = t;
        loop {
            if rest.ends_with(suffix) {
                return Some(kind);
            }
            match rest.strip_suffix(')') {
                Some(s) => rest = s.trim_end(),
                None => break,
            }
        }
    }
    None
}

/// `(base, field)` for `base.field` / `a.b.c` operand ASTs (Python
/// `_infer_expr_type` multi-part ColumnRef 对偶).
fn num_str_field_parts(expr: &ogsql_parser::ast::Expr) -> Option<(String, String)> {
    match expr {
        ogsql_parser::ast::Expr::FieldAccess { object, field } => match object.as_ref() {
            ogsql_parser::ast::Expr::PlVariable(n) | ogsql_parser::ast::Expr::ColumnRef(n) => {
                Some((n.join("."), field.clone()))
            }
            _ => None,
        },
        ogsql_parser::ast::Expr::PlVariable(n) | ogsql_parser::ast::Expr::ColumnRef(n) if n.len() >= 2 => {
            Some((n[0].as_str().to_string(), n[n.len() - 1].as_str().to_string()))
        }
        _ => None,
    }
}

/// The record/map base must be Map/Object-typed, a cursor/loop record var, or
/// undeclared (Python applies the name heuristic to undeclared bases too).
fn num_str_map_like_base(base: &str, proc: &ProcedureInfo) -> bool {
    let bl = base.to_lowercase();
    if proc.loop_vars.contains(&bl) {
        return true;
    }
    let map_or_object = |t: &str| t.contains("Map") || t == "Object" || t.is_empty();
    if let Some(t) = proc.local_vars.get(&bl) {
        return map_or_object(t);
    }
    let bl_norm = bl.replace('_', "");
    for (vn, vt) in &proc.local_vars {
        if vn.to_lowercase().replace('_', "") == bl_norm {
            return map_or_object(vt);
        }
    }
    for p in &proc.parameters {
        if p.name.eq_ignore_ascii_case(base) {
            return map_or_object(&p.java_type);
        }
    }
    true
}

/// Python `_java_type_from_field_name` 对偶 — name heuristics only; BigDecimal
/// / Timestamp / unmatched fields return None (Python routes those through
/// compareTo / string semantics, out of this fix's scope).
fn num_str_field_kind(field: &str) -> Option<NumStrKind> {
    let col = field.to_lowercase();
    const STR_SUBS: [&str; 13] =
        ["name", "txt", "text", "info", "desc", "msg", "remark", "comment", "label", "status", "code", "type", "flag"];
    if STR_SUBS.iter().any(|s| col.contains(s)) {
        return None;
    }
    let is_long = col == "id"
        || col.ends_with("_id")
        || col.ends_with("_ids")
        || col == "no"
        || col.ends_with("_no")
        || col.contains("_seq");
    if is_long {
        return Some(NumStrKind::Long);
    }
    const BD_SUBS: [&str; 7] = ["amount", "balance", "price", "qty", "quantity", "total", "salary"];
    if BD_SUBS.iter().any(|s| col.contains(s)) {
        return None;
    }
    if ["count", "cnt", "num"].iter().any(|s| col.contains(s)) {
        return Some(NumStrKind::Int);
    }
    if ["date", "time", "stamp"].iter().any(|s| col.contains(s)) {
        return None;
    }
    None
}

/// Null-safe primitive numeric render: `((Number) (e != null ? e : 0L)).longValue()`.
/// Used both for raw `.get/.getOrDefault` Object reads and for the nullable
/// `(x == null ? null : ((Number) x).longValue())` ternary form (which yields
/// `Long` — `== lit` on it would unbox-NPE, so it is normalized here).
fn num_str_nullable_wrap(expr: &str, kind: NumStrKind) -> String {
    format!("((Number) ({} != null ? {} : {})).{}()", expr, expr, kind.null_default(), kind.value_fn())
}

/// Resolve one comparison operand to `(kind, java_expr)` when it is numeric in
/// the batch4a sense: a `.longValue()/.intValue()/.doubleValue()` tail, or a
/// record/map field read whose name heuristic is numeric.
fn num_str_numeric_operand(
    rendered: &str,
    ast: &ogsql_parser::ast::Expr,
    proc: &ProcedureInfo,
) -> Option<(NumStrKind, String)> {
    let t = rendered.trim();
    if t.is_empty() || t == "null" || t.contains("/* TOBEFIX") {
        return None;
    }
    // Optional/map-unwrap forms and parse calls already produce primitives or
    // non-Number types — leave them to the existing comparison paths.
    if t.contains("Optional.ofNullable") || t.contains(".orElse(") {
        return None;
    }
    if let Some(kind) = num_str_kind_tail(t) {
        if !t.contains("? null :") {
            // Already primitive-producing (`((Number) x).longValue()` etc.).
            return Some((kind, t.to_string()));
        }
        // Nullable ternary yields a boxed Long/Integer — normalize to a
        // primitive so `== literal` cannot unbox-NPE.
        return Some((kind, num_str_nullable_wrap(t, kind)));
    }
    let (base, field) = num_str_field_parts(ast)?;
    if !num_str_map_like_base(&base, proc) {
        return None;
    }
    let kind = num_str_field_kind(&field)?;
    if !(t.contains(".get(") || t.contains("getOrDefault(")) {
        return None;
    }
    Some((kind, num_str_nullable_wrap(t, kind)))
}

/// Python `_num_str_literal_java` 对偶 — render a SQL string-literal payload
/// as a Java numeric literal for `kind`; None when not numeric (caller falls
/// back to `Xxx.parseXxx`, ≈ ORA-01722 at runtime).
fn num_str_literal_java(text: &str, kind: NumStrKind) -> Option<String> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(n) = t.parse::<i64>() {
        return Some(match kind {
            NumStrKind::Long => format!("{}L", n),
            NumStrKind::Int => {
                if (i32::MIN as i64..=i32::MAX as i64).contains(&n) {
                    n.to_string()
                } else {
                    format!("{}L", n)
                }
            }
            NumStrKind::Double => format!("{}.0d", n),
        });
    }
    if let Ok(f) = t.parse::<f64>() {
        if !f.is_finite() {
            return None;
        }
        let mut s = t.to_string();
        if s.starts_with('.') {
            s = format!("0{}", s);
        }
        if s.ends_with('.') {
            s.push('0');
        }
        return Some(format!("{}d", s));
    }
    None
}

/// Adapt the String side of a numeric-vs-String `=`/`<>`: literal → numeric
/// literal (or parseXxx fallback), String-typed expr → `Xxx.parseXxx(expr)`.
fn num_str_adapt_side(rendered: &str, kind: NumStrKind, proc: &ProcedureInfo) -> Option<String> {
    let t = rendered.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        let payload = &t[1..t.len() - 1];
        return Some(num_str_literal_java(payload, kind).unwrap_or_else(|| format!("{}({})", kind.parse_fn(), t)));
    }
    if t != "null" && !t.contains("parse") && looks_string_expr(t, proc) {
        return Some(format!("{}({})", kind.parse_fn(), t));
    }
    None
}

/// Python `_num_str_equality_fix` 对偶. Returns adapted `(left, right)` when
/// exactly one side is numeric-kind and the other is a String literal/expr.
fn num_str_equality_fix(
    l: &str,
    r: &str,
    left: &ogsql_parser::ast::Expr,
    right: &ogsql_parser::ast::Expr,
    proc: &ProcedureInfo,
) -> Option<(String, String)> {
    if let Some((kind, num)) = num_str_numeric_operand(r, right, proc) {
        if let Some(ad) = num_str_adapt_side(l, kind, proc) {
            return Some((ad, num));
        }
    }
    if let Some((kind, num)) = num_str_numeric_operand(l, left, proc) {
        if let Some(ad) = num_str_adapt_side(r, kind, proc) {
            return Some((num, ad));
        }
    }
    None
}

// ── Issue #144 batch4d: compareTo/比较 数值适配（Python `_str_expr_num_compare`
// + is_bd String→BigDecimal + Issue#40 数字字符串字面量 BigDecimal 对偶）──

/// 操作数的声明 Java 类型：字符串字面量 → "String"；其余经
/// `resolve_var_java_type`（局部/参数/包变量）；不可解析 → ""。
fn batch4d_operand_type(ast: &ogsql_parser::ast::Expr, java: &str, proc: &ProcedureInfo) -> String {
    use ogsql_parser::ast::{Expr, Literal};
    if matches!(ast, Expr::Literal(Literal::String(_))) {
        return "String".to_string();
    }
    // Issue #144 batch5 carrier: AST 感知返回类型（Python `_infer_expr_type`
    // 的 _NUMERIC/_STRING_FUNC_RETURN 子集）。`iStr.length` 渲染成
    // `iStr.length()`，resolve_var_java_type 按首段变量 `iStr`（String）误判，
    // 产生 `Integer.parseInt(iStr.length())` —— int 实参传 String 形参。
    match ast {
        Expr::FunctionCall { name, .. } => {
            let f = name.last().map(|s| s.to_lowercase()).unwrap_or_default();
            if matches!(
                f.as_str(),
                "length" | "lengthb" | "instr" | "ascii" | "sign" | "mod" | "trunc" | "jsonb_array_length"
            ) {
                return "Integer".to_string();
            }
            if matches!(
                f.as_str(),
                "abs"
                    | "ceil"
                    | "floor"
                    | "power"
                    | "sqrt"
                    | "log"
                    | "exp"
                    | "sin"
                    | "cos"
                    | "tan"
                    | "asin"
                    | "acos"
                    | "atan"
                    | "atan2"
                    | "radians"
                    | "degrees"
                    | "round"
            ) {
                return "Double".to_string();
            }
            if f == "to_number" {
                return "Long".to_string();
            }
            if matches!(
                f.as_str(),
                "upper"
                    | "lower"
                    | "trim"
                    | "replace"
                    | "concat"
                    | "lpad"
                    | "rpad"
                    | "rtrim"
                    | "ltrim"
                    | "chr"
                    | "substr"
                    | "substrb"
                    | "substring"
                    | "to_char"
                    | "to_clob"
                    | "reverse"
                    | "repeat"
                    | "initcap"
                    | "regexp_replace"
                    | "regexp_like"
                    | "left"
                    | "right"
                    | "split_part"
                    | "translate"
                    | "overlay"
            ) {
                return "String".to_string();
            }
        }
        Expr::SpecialFunction { name, .. } => {
            let f = name.to_lowercase();
            if matches!(
                f.as_str(),
                "substr" | "substring" | "overlay" | "trim" | "convert" | "replace" | "to_char" | "group_concat"
            ) {
                return "String".to_string();
            }
            if matches!(f.as_str(), "position" | "extract") {
                return "Integer".to_string();
            }
        }
        _ => {}
    }
    // RECORD/rowtype 字段读：声明字段类型优先（Python `_infer_expr_type`
    // 对偶）。`v_summary.total_salary`(NUMERIC) 渲染为 Map.getOrDefault，
    // 渲染侧兜底只能推出 ""/Object，compareTo 落在 raw Object 上编译失败。
    if let ogsql_parser::ast::Expr::FieldAccess { object, field } = ast {
        let base = match object.as_ref() {
            ogsql_parser::ast::Expr::PlVariable(n) | ogsql_parser::ast::Expr::ColumnRef(n) => n.join("."),
            _ => String::new(),
        };
        if !base.is_empty() {
            if let Some(t) = record_field_java_type(proc, &base, field) {
                return t;
            }
        }
    }
    // 渲染侧兜底：方法返回类型先于变量名前缀推断。
    let j = java.trim();
    if j.ends_with(".longValue()")
        || j.ends_with(".intValue()")
        || j.ends_with(".shortValue()")
        || j.ends_with(".byteValue()")
    {
        return "long".to_string();
    }
    if j.ends_with(".doubleValue()") || j.ends_with(".floatValue()") {
        return "double".to_string();
    }
    if j.ends_with(".length()")
        || j.ends_with(".size()")
        || j.contains(".compareTo(")
        || j.contains(".indexOf(")
        || j.contains(".lastIndexOf(")
    {
        return "int".to_string();
    }
    if j.starts_with("Integer.parseInt(") {
        return "Integer".to_string();
    }
    if j.starts_with("Long.parseLong(") {
        return "Long".to_string();
    }
    if j.starts_with("Double.parseDouble(") {
        return "Double".to_string();
    }
    if j.starts_with("Float.parseFloat(") {
        return "Float".to_string();
    }
    if j.starts_with("String.valueOf(") {
        return "String".to_string();
    }
    if j.starts_with("java.math.BigDecimal.valueOf(") || j.starts_with("new java.math.BigDecimal(") {
        return "java.math.BigDecimal".to_string();
    }
    resolve_var_java_type(java, proc).unwrap_or_default()
}

fn batch4d_ast_is_numeric_literal(e: &ogsql_parser::ast::Expr) -> bool {
    use ogsql_parser::ast::{Expr, Literal};
    matches!(e, Expr::Literal(Literal::Integer(_) | Literal::Float(_)))
}

fn batch4d_ast_is_numeric_string_literal(e: &ogsql_parser::ast::Expr) -> bool {
    use ogsql_parser::ast::{Expr, Literal};
    matches!(e, Expr::Literal(Literal::String(s)) if s.trim().parse::<f64>().is_ok())
}

fn batch4d_ast_is_func_or_colref(e: &ogsql_parser::ast::Expr) -> bool {
    use ogsql_parser::ast::Expr;
    matches!(e, Expr::FunctionCall { .. } | Expr::ColumnRef(_) | Expr::ColumnRefOuterJoin(_))
}

/// String →  boxed 数值类型（`_coerce_type` String→numeric 对偶；
/// `""`/`''` → null，避免 parseXxx("") 运行时 NumberFormatException）。
fn batch4d_coerce_string_to_num(expr: &str, boxed: &str) -> String {
    let e = expr.trim();
    if e == "\"\"" || e == "''" {
        return "null".to_string();
    }
    match boxed {
        "Integer" => format!("Integer.parseInt({})", expr),
        "Long" => format!("Long.parseLong({})", expr),
        "Double" => format!("Double.parseDouble({})", expr),
        "Float" => format!("Float.parseFloat({})", expr),
        "java.math.BigDecimal" => format!("new java.math.BigDecimal({})", expr),
        _ => expr.to_string(),
    }
}

/// is_bd 分支的单侧操作数（Python 11471-11486 对偶）：数值/Integer 字面量
/// 与 Integer/int 类型 → `BigDecimal.valueOf`；String 类型 → `new BigDecimal`。
fn batch4d_bd_operand(java: &str, ast: &ogsql_parser::ast::Expr, ty: &str) -> String {
    // Python 仅覆盖 Integer/int → valueOf；Long/Double/Float 裸传会产生
    // compareTo(Long) 编译错误，这里一并走 valueOf（编译安全，语义等价）。
    let numeric_ty = matches!(ty, "Integer" | "int" | "Long" | "long" | "Double" | "double" | "Float" | "float");
    if (batch4d_ast_is_numeric_literal(ast) || numeric_ty) && !java.contains("BigDecimal") {
        return format!("java.math.BigDecimal.valueOf({})", java);
    }
    if ty == "String" {
        let e = if java.contains(".get(") { format!("String.valueOf({})", java) } else { java.to_string() };
        return format!("new java.math.BigDecimal({})", e);
    }
    // batch5f (Python `_is_primitive_producing` 回退): 类型未识别但表达式本身
    // 产出 primitive（`.size()`/`.compareTo(`/算术/parseXxx 等）时按 valueOf 包。
    if is_primitive_producing(java) && !java.contains("BigDecimal") {
        return format!("java.math.BigDecimal.valueOf({})", java);
    }
    java.to_string()
}

/// 比较运算前置修正：返回 Some(完整比较表达式) 时调用方直接返回。
/// 覆盖 Python batch4d 三类形态，均先于既有 is_str/is_bd/Objects.equals 级联。
fn batch4d_compare_fix(
    l: &str,
    r: &str,
    left: &ogsql_parser::ast::Expr,
    right: &ogsql_parser::ast::Expr,
    proc: &ProcedureInfo,
    op: &str,
) -> Option<String> {
    if !matches!(op, ">" | "<" | ">=" | "<=" | "=" | "<>" | "!=") {
        return None;
    }
    let lt = batch4d_operand_type(left, l, proc);
    let rt = batch4d_operand_type(right, r, proc);
    let is_bd = lt.contains("BigDecimal") || rt.contains("BigDecimal");
    let cmp_map = match op {
        "<" => "<",
        ">" => ">",
        "<=" => "<=",
        ">=" => ">=",
        "=" | "==" => "==",
        "<>" | "!=" => "!=",
        _ => return None,
    };

    // 1) `_str_expr_num_compare`: String × 非 BigDecimal 数值类型 →
    //    String 侧 parseXxx 后按操作符直比（= / <> 同样覆盖）。
    if lt != rt && !is_bd {
        let cand = if lt == "String" {
            Some((true, rt.as_str()))
        } else if rt == "String" {
            Some((false, lt.as_str()))
        } else {
            None
        };
        if let Some((str_left, num_type)) = cand {
            if matches!(num_type, "Integer" | "int" | "Long" | "long" | "Double" | "double" | "Float" | "float") {
                let str_ast = if str_left { left } else { right };
                let num_ast = if str_left { right } else { left };
                let str_is_num_lit = batch4d_ast_is_numeric_string_literal(str_ast);
                if !str_is_num_lit && !batch4d_ast_is_numeric_literal(num_ast) {
                    let mut str_expr = if str_left { l.to_string() } else { r.to_string() };
                    if str_expr.contains(".get(") {
                        str_expr = format!("String.valueOf({})", str_expr);
                    }
                    let num_expr = if str_left { r.to_string() } else { l.to_string() };
                    let boxed = match num_type {
                        "int" => "Integer",
                        "long" => "Long",
                        "double" => "Double",
                        "float" => "Float",
                        t => t,
                    };
                    let str_num = batch4d_coerce_string_to_num(&str_expr, boxed);
                    let (l2, r2) = if str_left { (str_num, num_expr) } else { (num_expr, str_num) };
                    return Some(format!("{} {} {}", l2, cmp_map, r2));
                }
            }
        }
    }

    // 2) is_bd：任一侧声明类型含 BigDecimal → compareTo；String 侧
    //    `new BigDecimal(x)`，数值/Integer 侧 `BigDecimal.valueOf`。
    if is_bd {
        let l2 = batch4d_bd_operand(l, left, &lt);
        let r2 = batch4d_bd_operand(r, right, &rt);
        return Some(format!("{}.compareTo({}) {} 0", l2, r2, cmp_map));
    }

    // 3) is_str + 任一侧数字字符串字面量（Issue #40 扩展）：非函数/列引用
    //    另一侧 → 双侧 `new BigDecimal` compareTo（仅序比较）。
    if matches!(op, ">" | "<" | ">=" | "<=")
        && (lt == "String" || rt == "String")
        && (batch4d_ast_is_numeric_string_literal(left) || batch4d_ast_is_numeric_string_literal(right))
    {
        let other_is_func = [left, right].iter().any(|e| batch4d_ast_is_func_or_colref(e));
        if !other_is_func {
            let mut lj = l.to_string();
            let mut rj = r.to_string();
            if lt != "String" && lj.contains(".get(") {
                lj = format!("String.valueOf({})", lj);
            }
            if rt != "String" && rj.contains(".get(") {
                rj = format!("String.valueOf({})", rj);
            }
            return Some(format!(
                "new java.math.BigDecimal({}).compareTo(new java.math.BigDecimal({})) {} 0",
                lj, rj, op
            ));
        }
    }
    None
}

fn type_cast_to_java(expr: &ogsql_parser::ast::Expr, type_name: &str, proc: &ProcedureInfo) -> String {
    let inner = expr_to_java(expr, proc);
    let lower = type_name.to_lowercase();
    match lower.as_str() {
        s if s.contains("bigint") || s.contains("int8") => format!("((Long) {})", inner),
        s if s.contains("integer") || s == "int" || s == "int4" => format!("((Integer) {})", inner),
        s if s.contains("numeric") || s.contains("decimal") => {
            if inner.contains("String.valueOf(") && !inner.starts_with('"') {
                "java.math.BigDecimal.ZERO".to_string()
            } else if inner.starts_with("new java.math.BigDecimal")
                || (inner.contains(".valueOf(") && inner.contains("BigDecimal"))
            {
                format!("((java.math.BigDecimal) {})", inner)
            } else if inner == "null" || inner.contains("/* aggregate:") {
                "java.math.BigDecimal.ZERO".to_string()
            } else {
                let inner_trimmed = inner.trim();
                let is_literal = inner_trimmed.chars().all(|c| c.is_ascii_digit() || c == '.');
                if is_literal && !inner_trimmed.is_empty() {
                    format!("new java.math.BigDecimal(\"{}\")", inner_trimmed)
                } else {
                    format!("java.math.BigDecimal.valueOf(((Number) java.util.Objects.requireNonNullElse({}, 0L)).longValue())", inner)
                }
            }
        }
        s if s.contains("varchar") || s.contains("text") || s.contains("char") => {
            if inner == "null" {
                "\"\"".to_string()
            } else {
                format!("String.valueOf({})", inner)
            }
        }
        s if s.contains("bool") => format!("((Boolean) {})", inner),
        s if s.contains("timestamp") => {
            if inner.starts_with('"') {
                // timestamptz '1970-01-01' — string literal must parse, not cast;
                // Timestamp.valueOf requires the time part, pad date-only literals.
                let lit = &inner[1..inner.len() - 1];
                let padded =
                    if lit.len() <= 10 && !lit.contains(':') { format!("{} 00:00:00", lit) } else { lit.to_string() };
                format!("java.sql.Timestamp.valueOf(\"{}\")", padded)
            } else {
                format!("((java.sql.Timestamp) {})", inner)
            }
        }
        s if s.contains("date") => {
            if inner.starts_with('"') {
                format!("java.sql.Date.valueOf({})", inner)
            } else if inner.contains("Timestamp") {
                format!("new java.sql.Date(({}).getTime())", inner)
            } else if inner.contains("java.time.LocalDate") || inner.contains(".toLocalDate()") {
                format!("java.sql.Date.valueOf({})", inner)
            } else if resolve_var_java_type(&inner, proc).map(|t| t.contains("Timestamp")).unwrap_or(false) {
                // A Timestamp-typed variable must not be sibling-cast to
                // java.sql.Date (Timestamp/Date both extend java.util.Date).
                format!("new java.sql.Date(({}).getTime())", inner)
            } else {
                format!("((java.sql.Date) {})", inner)
            }
        }
        s if s.contains("interval") => {
            // `(x || ' day')::interval` in a numeric context must produce the
            // numeric value, not a "N day" string that later parseLong rejects.
            if let Some((value_java, _unit)) = interval_count_unit_inner(expr, proc) {
                format!("(long)({})", value_java)
            } else {
                format!("String.valueOf({})", inner)
            }
        }
        _ => format!("String.valueOf({})", inner),
    }
}

fn is_integer_type(expr_str: &str, proc: &ProcedureInfo) -> bool {
    let name = expr_str.trim();
    let base = name.split(['.', '(']).next().unwrap_or(name);
    if let Some(ty) = proc.local_vars.get(&base.to_lowercase()) {
        let t = ty.as_str();
        return t == "int" || t == "long" || t == "Integer" || t == "Long";
    }
    let base_lower = base.to_lowercase().replace("_", "");
    for (var_name, var_type) in &proc.local_vars {
        let var_lower = var_name.to_lowercase().replace("_", "");
        if var_lower == base_lower {
            let t = var_type.as_str();
            return t == "int" || t == "long" || t == "Integer" || t == "Long";
        }
    }
    for p in &proc.parameters {
        let p_lower = p.name.to_lowercase().replace("_", "");
        if p_lower == base_lower || crate::naming::snake_to_camel(&p.name) == base {
            return p.java_type == "int" || p.java_type == "long" || p.java_type == "Integer" || p.java_type == "Long";
        }
    }
    if let Some(vi) = proc.package_vars.get(base) {
        let t = vi.java_type.as_str();
        return t == "int" || t == "long" || t == "Integer" || t == "Long";
    }
    false
}

fn case_to_java(
    operand: &Option<Box<ogsql_parser::ast::Expr>>,
    whens: &[ogsql_parser::ast::WhenClause],
    else_expr: &Option<Box<ogsql_parser::ast::Expr>>,
    proc: &ProcedureInfo,
) -> String {
    let mut parts = Vec::new();
    let results_java: Vec<String> = whens.iter().map(|w| expr_to_java(&w.result, proc)).collect();
    let else_java = else_expr.as_ref().map(|e| expr_to_java(e, proc));
    let has_bd_branch = results_java.iter().any(|r| is_bigdecimal_var(r, proc))
        || else_java.as_ref().is_some_and(|e| is_bigdecimal_var(e, proc));
    for (i, when) in whens.iter().enumerate() {
        let cond = match operand {
            Some(op) => {
                let op_java = expr_to_java(op, proc);
                let when_java = expr_to_java(&when.condition, proc);
                // Issue #153: `==` on the generic-<T> stub vs a primitive does
                // not compile — route through Objects.equals (it throws anyway).
                let stub_involved =
                    op_java.contains("fluxgaussUnresolvedFn(") || when_java.contains("fluxgaussUnresolvedFn(");
                if !stub_involved && (is_integer_type(&op_java, proc) || is_integer_type(&when_java, proc)) {
                    format!("{} == {}", op_java, when_java)
                } else {
                    format!("{}.equals({})", op_java, when_java)
                }
            }
            None => {
                let c = expr_to_java(&when.condition, proc);
                // Issue #153: generic-<T> stub needs Boolean in ternary-cond
                // position (it throws anyway).
                if c.contains("fluxgaussUnresolvedFn(") && !c.trim_start().starts_with("(Boolean)") {
                    format!("(Boolean) ({})", c)
                } else {
                    c
                }
            }
        };
        let result = if has_bd_branch && !is_bigdecimal_var(&results_java[i], proc) {
            wrap_bigdecimal(&results_java[i], false, proc)
        } else {
            results_java[i].clone()
        };
        if i == 0 {
            parts.push(format!("({} ? {} ", cond, result));
        } else {
            parts.push(format!(": {} ? {} ", cond, result));
        }
    }
    match &else_java {
        Some(ej) => {
            let result = if has_bd_branch && !is_bigdecimal_var(ej, proc) {
                wrap_bigdecimal(ej, false, proc)
            } else {
                ej.clone()
            };
            parts.push(format!(": {})", result));
        }
        None => parts.push(": null)".into()),
    }
    parts.join("")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_proc() -> ProcedureInfo {
        ProcedureInfo::new("pkg.test".into(), "pkg".into(), "test".into())
    }

    #[test]
    fn test_resolve_var_java_type_maps_rendered_camel_case_to_snake_case() {
        let mut proc = empty_proc();
        proc.local_vars.insert("v_flag".into(), "String".into());

        assert_eq!(resolve_var_java_type("vFlag", &proc), Some("String".into()));
    }

    #[test]
    fn test_produces_double_detects_decimal_and_double_operations() {
        assert!(produces_double("vFlag * 0.5"));
        assert!(produces_double("Double.parseDouble(vFlag) * 2"));
        assert!(produces_double("total / count"));
        assert!(produces_double("Math.sqrt(total)"));
        assert!(produces_double("value * 1.0e3"));
    }

    #[test]
    fn test_produces_double_preserves_integral_arithmetic_passthrough() {
        assert!(!produces_double("left + right"));
        assert!(!produces_double("left * 2"));
    }

    #[test]
    fn test_literal_integer() {
        let proc = empty_proc();
        assert_eq!(
            expr_to_java(&ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(42)), &proc),
            "42"
        );
    }

    #[test]
    fn test_literal_string() {
        let proc = empty_proc();
        assert_eq!(
            expr_to_java(&ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String("hello".into())), &proc),
            "\"hello\""
        );
    }

    #[test]
    fn test_literal_boolean_true() {
        let proc = empty_proc();
        assert_eq!(
            expr_to_java(&ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Boolean(true)), &proc),
            "true"
        );
    }

    #[test]
    fn test_literal_boolean_false() {
        let proc = empty_proc();
        assert_eq!(
            expr_to_java(&ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Boolean(false)), &proc),
            "false"
        );
    }

    #[test]
    fn test_literal_null() {
        let proc = empty_proc();
        assert_eq!(expr_to_java(&ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Null), &proc), "null");
    }

    #[test]
    fn test_and_or_null_operand_degrades_to_false() {
        // Issue #192 round 3: AND/OR/NOT preserve SQL three-valued logic in
        // value position via `_and3`/`_or3`/`_not3` — a NULL operand stays
        // NULL (not folded to false); condition boundaries fold UNKNOWN
        // via `Boolean.TRUE.equals` in `bool_expr_to_java`.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_flag".into(), "boolean".into());
        let flag =
            || Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_flag".into()])) as Box<ogsql_parser::ast::Expr>;
        let nul = || Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Null));
        let and = ogsql_parser::ast::Expr::BinaryOp { left: flag(), op: "AND".into(), right: nul() };
        assert_eq!(expr_to_java(&and, &proc), "_and3(vFlag, null)");
        let or = ogsql_parser::ast::Expr::BinaryOp { left: flag(), op: "OR".into(), right: nul() };
        assert_eq!(expr_to_java(&or, &proc), "_or3(vFlag, null)");
        // Parenthesized NULL (the delivery-observed `(null)` shape) too.
        let paren_null = || {
            Box::new(ogsql_parser::ast::Expr::Parenthesized(Box::new(ogsql_parser::ast::Expr::Literal(
                ogsql_parser::ast::Literal::Null,
            )))) as Box<ogsql_parser::ast::Expr>
        };
        let and_p = ogsql_parser::ast::Expr::BinaryOp { left: flag(), op: "AND".into(), right: paren_null() };
        assert_eq!(expr_to_java(&and_p, &proc), "_and3(vFlag, (null))");
        // Non-null operands on a PROVABLY non-null (primitive boolean) var
        // emit plain `&&` — the helper is only emitted when an operand can
        // actually hold NULL.
        let and_ok = ogsql_parser::ast::Expr::BinaryOp {
            left: flag(),
            op: "AND".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Boolean(true))),
        };
        assert_eq!(expr_to_java(&and_ok, &proc), "(vFlag && true)");

        // A BOXED Boolean var can hold NULL → `_and3` preserves 3VL even
        // when the other operand is a non-null literal.
        proc.local_vars.insert("v_bflag".into(), "Boolean".into());
        let bflag =
            || Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_bflag".into()])) as Box<ogsql_parser::ast::Expr>;
        let and_b = ogsql_parser::ast::Expr::BinaryOp {
            left: bflag(),
            op: "AND".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Boolean(true))),
        };
        assert_eq!(expr_to_java(&and_b, &proc), "_and3(vBflag, true)");
    }

    #[test]
    fn test_column_ref_simple() {
        // v_status is declared as a local var: Task 6 removes the compile-unsafe
        // "any bare name → camel" fallback, so this must resolve via a known
        // variable, not merely rely on being an unresolved-name coincidence.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_status".into(), "String".into());
        assert_eq!(expr_to_java(&ogsql_parser::ast::Expr::ColumnRef(vec!["v_status".into()]), &proc), "vStatus");
    }

    #[test]
    fn test_column_ref_found() {
        let proc = empty_proc();
        assert_eq!(expr_to_java(&ogsql_parser::ast::Expr::ColumnRef(vec!["FOUND".into()]), &proc), "found");
    }

    #[test]
    fn test_column_ref_null() {
        let proc = empty_proc();
        assert_eq!(expr_to_java(&ogsql_parser::ast::Expr::ColumnRef(vec!["NULL".into()]), &proc), "null");
    }

    #[test]
    fn test_type_cast_timestamp_var_to_date_uses_get_time() {
        // #103 DwdService:100/137 — `vM::date` where vM is a Timestamp local must
        // compile as new java.sql.Date(vM.getTime()); java.sql.Timestamp and
        // java.sql.Date are sibling classes, so ((java.sql.Date) vM) fails javac.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_m".into(), "java.sql.Timestamp".into());
        let cast = ogsql_parser::ast::Expr::TypeCast {
            expr: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_m".into()])),
            type_name: ogsql_parser::ast::DataType::Date,
            default: None,
            format: None,
        };
        let out = expr_to_java(&cast, &proc);
        assert!(out.starts_with("new java.sql.Date("), "Timestamp var cast to date must use getTime(), got: {}", out);
        assert!(!out.contains("(java.sql.Date) vM"), "must not sibling-cast Timestamp to Date, got: {}", out);
    }

    #[test]
    fn test_assignment_out_integer_param_long_expr_uses_int_value() {
        // #103 DwdService:102/139 — `o_months := o_months + 1` produces a long
        // expression (safe_long_value), but oMonths is AtomicReference<Integer>;
        // .set(long) fails javac — must narrow with ((Number)(...)).intValue().
        let mut proc = empty_proc();
        let p = crate::types::Parameter {
            name: "o_months".into(),
            java_type: "Integer".into(),
            sql_type: "number".into(),
            mode: Some(crate::types::ParamMode::Out),
            default_value: None,
        };
        proc.parameters.push(p);
        let target = ogsql_parser::ast::Expr::PlVariable(vec!["o_months".into()]);
        let value = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(ogsql_parser::ast::Expr::PlVariable(vec!["o_months".into()])),
            op: "+".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(1))),
        };
        let out = assignment_to_java(&target, &value, &proc);
        assert!(out.contains(".intValue()"), "Integer OUT param must narrow long expression, got: {}", out);
        assert!(out.starts_with("oMonths.set("), "must use .set(), got: {}", out);
    }

    #[test]
    fn test_integer_narrow_does_not_match_100l_substring() {
        // (#114 review minor 9): `contains("0L")` matched the substring inside
        // 100L/1000L, wrongly narrowing them to int. Only the exact `0L` literal
        // (or a long-producing call) must be narrowed.
        assert!(is_long_literal("0L"));
        assert!(!is_long_literal("100L"));
        assert!(!is_long_literal("1000L"));
        assert!(!is_long_literal("999L"));
    }

    #[test]
    fn test_at_time_zone_expr_generates_zone_chain() {
        // ogagila EtlCore:63 — `now() AT TIME ZONE 'UTC'` must map to the
        // atZone(ZoneId.of(...)) chain; the previous fall-through emitted `null`
        // → `null.toInstant()` compile error.
        let proc = empty_proc();
        let expr = ogsql_parser::ast::Expr::AtTimeZone {
            expr: Box::new(ogsql_parser::ast::Expr::FunctionCall {
                name: vec!["now".into()],
                args: vec![],
                distinct: false,
                over: None,
                filter: None,
                within_group: vec![],
                separator: None,
                default: None,
                conversion_format: None,
                builtin: None,
                agg_from: None,
            }),
            zone: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String("UTC".into()))),
        };
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("atZone(java.time.ZoneId.of(\"UTC\"))"), "got: {}", out);
        assert!(!out.contains("null.toInstant"), "must not emit null.toInstant, got: {}", out);
        assert!(!out.starts_with("null"), "AtTimeZone must not fall through to null, got: {}", out);
    }

    #[test]
    fn test_at_time_zone_wraps_date_input_before_to_instant() {
        // (#114 review minor 4): `d AT TIME ZONE 'UTC'` where d is java.sql.Date —
        // Date.toInstant() throws UnsupportedOperationException, so the input
        // must be wrapped in a Timestamp first (mirrors the DATE_TRUNC guard).
        let mut proc = empty_proc();
        proc.local_vars.insert("v_d".into(), "java.sql.Date".into());
        let expr = ogsql_parser::ast::Expr::AtTimeZone {
            expr: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_d".into()])),
            zone: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String("UTC".into()))),
        };
        let out = expr_to_java(&expr, &proc);
        assert!(
            out.contains("new java.sql.Timestamp(vD.getTime()).toInstant()"),
            "Date input must be wrapped in Timestamp before toInstant, got: {}",
            out
        );
    }

    #[test]
    fn test_binary_op_promoted_local_deref() {
        // fastaas SplitTradeStep3Sh:4118 — `cjje * v_return_rate_org` where the
        // RHS is a promoted local (AtomicReference) must deref to .get().
        let mut proc = empty_proc();
        proc.out_local_vars.insert("v_return_rate_org".into(), "AtomicReference<Long>".into());
        proc.local_vars.insert("v_return_rate_org".into(), "Long".into());
        let expr = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(5))),
            op: "*".into(),
            right: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_return_rate_org".into()])),
        };
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("vReturnRateOrg.get()"), "promoted var must be deref'd in arithmetic, got: {}", out);
    }

    #[test]
    fn test_binary_op_derefs_pending_promotion() {
        // fastaas SplitTradeStep3Sh:4118 — promotion is queued by an earlier
        // cross-pkg OUT call but only drained at analyze end; arithmetic
        // processed in between must still deref via the pending queue.
        crate::expr::queue_out_promotion("v_return_rate_org".into(), "AtomicReference<Long>".into());
        let mut proc = empty_proc();
        proc.local_vars.insert("v_return_rate_org".into(), "Long".into());
        let expr = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(5))),
            op: "*".into(),
            right: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_return_rate_org".into()])),
        };
        let out = expr_to_java(&expr, &proc);
        // (#115 review #10): drain before the assert — if the assert panics the
        // thread-local queue must still be empty or it leaks into other tests.
        let drained = crate::expr::take_pending_out_promotions();
        assert!(drained.len() == 1, "expected one queued promotion, got: {:?}", drained);
        assert!(out.contains("vReturnRateOrg.get()"), "queued promotion must be deref'd in arithmetic, got: {}", out);
    }

    #[test]
    fn test_assignment_rhs_derefs_promoted_var() {
        // M5 (#114 review): `v_sum := v_return_rate_org` where the RHS is a
        // promoted local (AtomicReference<Long>) must deref to the value —
        // a bare AtomicReference on the RHS fails javac.
        let mut proc = empty_proc();
        proc.out_local_vars.insert("v_return_rate_org".into(), "AtomicReference<Long>".into());
        proc.local_vars.insert("v_return_rate_org".into(), "Long".into());
        proc.local_vars.insert("v_sum".into(), "Long".into());
        let target = ogsql_parser::ast::Expr::PlVariable(vec!["v_sum".into()]);
        let value = ogsql_parser::ast::Expr::PlVariable(vec!["v_return_rate_org".into()]);
        let out = assignment_to_java(&target, &value, &proc);
        assert!(out.contains("vReturnRateOrg.get()"), "assignment RHS must deref promoted var, got: {}", out);
    }

    #[test]
    fn test_bool_cond_derefs_promoted_var() {
        // M5 (#114 review): `IF v_flag THEN` where v_flag is a promoted local
        // (AtomicReference<Boolean>) must deref — a bare ref is always non-null
        // and wrong for the condition.
        let mut proc = empty_proc();
        proc.out_local_vars.insert("v_flag".into(), "AtomicReference<Boolean>".into());
        proc.local_vars.insert("v_flag".into(), "Boolean".into());
        let expr = ogsql_parser::ast::Expr::ColumnRef(vec!["v_flag".into()]);
        let out = bool_expr_to_java(&expr, &proc);
        // Issue #192: the dereferenced `.get()` result is a nullable Boolean —
        // the condition is wrapped in Boolean.TRUE.equals (NULL→false).
        assert!(out == "Boolean.TRUE.equals(vFlag.get())", "boolean condition must deref promoted var, got: {}", out);
    }

    #[test]
    fn test_rowtype_field_access_typed_extraction() {
        // ogagila plan_increment: v_wm is dw.etl_watermark%ROWTYPE; field
        // access must emit typed extraction (Timestamp cast / null-safe Long).
        let mut proc = empty_proc();
        proc.local_vars.insert("v_wm".into(), "Map<String, Object>".into());
        let mut fields = std::collections::HashMap::new();
        fields.insert("wm_ts_value".to_string(), "java.sql.Timestamp".to_string());
        fields.insert("wm_id_value".to_string(), "Long".to_string());
        fields.insert("src_table".to_string(), "String".to_string());
        proc.rowtype_field_types.insert("v_wm".into(), fields);

        let ts = resolve_column_ref("v_wm.wm_ts_value", &proc);
        assert!(ts.contains("((java.sql.Timestamp)"), "got: {}", ts);
        assert!(ts.contains("getOrDefault"), "got: {}", ts);

        let id = resolve_column_ref("v_wm.wm_id_value", &proc);
        assert!(
            id.contains("vWm.getOrDefault(\"wmIdValue\", vWm.get(\"wm_id_value\")) == null ? null : ((Number) vWm.getOrDefault(\"wmIdValue\", vWm.get(\"wm_id_value\"))).longValue()"),
            "got: {}",
            id
        );

        let st = resolve_column_ref("v_wm.src_table", &proc);
        // Issue #144 R1-R1: scalar String fields cast to declared type too —
        // raw Object reads fail String-typed assignments/method calls.
        assert_eq!(
            st, "((String) vWm.getOrDefault(\"srcTable\", vWm.get(\"src_table\")))",
            "String field gets declared-type cast: {}",
            st
        );
    }

    #[test]
    fn test_binary_sub_rowtype_timestamp_field_uses_ts_branch() {
        // o_ts_from := v_wm.wm_ts_value - <interval>: the typed field access
        // produces ((java.sql.Timestamp) ...) which must route to the timestamp
        // subtraction branch, NOT the (Number) fallback.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_wm".into(), "Map<String, Object>".into());
        let mut fields = std::collections::HashMap::new();
        fields.insert("wm_ts_value".to_string(), "java.sql.Timestamp".to_string());
        proc.rowtype_field_types.insert("v_wm".into(), fields);
        let expr = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_wm".into(), "wm_ts_value".into()])),
            op: "-".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(5))),
        };
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("new java.sql.Timestamp("), "timestamp subtraction branch must fire, got: {}", out);
        assert!(!out.contains("(Number)"), "no (Number) cast on a Timestamp operand, got: {}", out);
    }

    #[test]
    fn test_interval_cast_numeric() {
        let proc = empty_proc();
        // (v_wm.lookback_days || ' day')::interval must not parseLong the string
        let cast = ogsql_parser::ast::Expr::TypeCast {
            expr: Box::new(ogsql_parser::ast::Expr::BinaryOp {
                left: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_wm".into(), "lookback_days".into()])),
                op: "||".into(),
                right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String(" day".into()))),
            }),
            type_name: ogsql_parser::ast::DataType::Interval(None),
            default: None,
            format: None,
        };
        let out = expr_to_java(&cast, &proc);
        assert!(!out.contains("parseLong"), "no parseLong on interval, got: {}", out);
    }

    #[test]
    fn test_date_plus_interval_year_uses_to_local_date() {
        // (#115 review #8): `Date + interval '1 year'` must stay java.sql.Date —
        // java.sql.Date has no toLocalDateTime, so the old year branch (which
        // always emitted Timestamp) produced a compile error.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_d".into(), "java.sql.Date".into());
        let date_expr = ogsql_parser::ast::Expr::TypeCast {
            expr: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String("2024-01-01".into()))),
            type_name: ogsql_parser::ast::DataType::Date,
            default: None,
            format: None,
        };
        let year_expr = ogsql_parser::ast::Expr::TypeCast {
            expr: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String("1 year".into()))),
            type_name: ogsql_parser::ast::DataType::Interval(None),
            default: None,
            format: None,
        };
        let expr =
            ogsql_parser::ast::Expr::BinaryOp { left: Box::new(date_expr), op: "+".into(), right: Box::new(year_expr) };
        let out = expr_to_java(&expr, &proc);
        assert!(
            out.contains(".toLocalDate().plusYears("),
            "Date + interval year must use toLocalDate().plusYears, got: {}",
            out
        );
    }

    #[test]
    fn test_is_null() {
        let mut proc = empty_proc();
        proc.local_vars.insert("v_status".into(), "String".into());
        let expr = ogsql_parser::ast::Expr::IsNull {
            expr: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_status".into()])),
            negated: false,
        };
        assert_eq!(expr_to_java(&expr, &proc), "vStatus == null");
    }

    #[test]
    fn test_is_not_null() {
        let mut proc = empty_proc();
        proc.local_vars.insert("v_status".into(), "String".into());
        let expr = ogsql_parser::ast::Expr::IsNull {
            expr: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_status".into()])),
            negated: true,
        };
        assert_eq!(expr_to_java(&expr, &proc), "vStatus != null");
    }

    #[test]
    fn test_binary_op_and() {
        let proc = empty_proc();
        let expr = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Boolean(true))),
            op: "AND".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Boolean(false))),
        };
        assert_eq!(expr_to_java(&expr, &proc), "(true && false)");
    }

    #[test]
    fn test_unary_negate() {
        let proc = empty_proc();
        let expr = ogsql_parser::ast::Expr::UnaryOp {
            op: "-".into(),
            expr: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(42))),
        };
        assert_eq!(expr_to_java(&expr, &proc), "(-42)");
    }

    #[test]
    fn test_parenthesized() {
        let proc = empty_proc();
        let expr = ogsql_parser::ast::Expr::Parenthesized(Box::new(ogsql_parser::ast::Expr::Literal(
            ogsql_parser::ast::Literal::Integer(1),
        )));
        assert_eq!(expr_to_java(&expr, &proc), "(1)");
    }

    #[test]
    fn test_column_ref_bare_prefixed_function_resolves_via_registry_not_prefix() {
        // Task 5: fnc_/fn_ prefixed bare zero-arg names resolve through the
        // cross-package function registry — no name-prefix heuristic is consulted.
        let mut proc = empty_proc();
        proc.all_proc_params.insert(
            "fncComGetday".into(),
            vec![GlobalFnEntry {
                svc_var: "issue79UnqualifiedFnCalleeService".into(),
                package: "issue_79_unqualified_fn_callee".into(),
                params: vec![],
                return_type: None,
                is_function: true,
                param_sig_types: Vec::new(),
            }],
        );
        assert_eq!(
            expr_to_java(&ogsql_parser::ast::Expr::ColumnRef(vec!["fnc_com_getday".into()]), &proc),
            "issue79UnqualifiedFnCalleeService.fncComGetday()"
        );
    }

    #[test]
    fn test_column_ref_local_var_shadows_same_name_zero_arg_function() {
        // PL/SQL shadowing: a declared local variable always wins over a
        // same-named sibling zero-arg procedure — variable lookup runs first.
        let mut proc = empty_proc();
        proc.local_vars.insert("fn_get_day".into(), "String".into());
        proc.package_proc_params.insert("fnGetDay".into(), vec![vec![]]);
        assert_eq!(expr_to_java(&ogsql_parser::ast::Expr::ColumnRef(vec!["fn_get_day".into()]), &proc), "fnGetDay");
    }

    #[test]
    fn test_column_ref_unknown_bare_name_falls_back_to_tobefix_null() {
        // Task 6: unknown bare identifier — absent from parameters/local vars/package
        // vars and from both function registries — must not emit a bare, undeclared
        // camelCase identifier (that doesn't compile). It emits a compile-safe
        // TOBEFIX-marked `null` instead, and the marker text carries enough info
        // (name + source file + proc) for the report scan (analyze::collect_tobefix_warnings).
        let proc = empty_proc();
        let out = expr_to_java(&ogsql_parser::ast::Expr::ColumnRef(vec!["some_unknown_thing".into()]), &proc);
        assert!(out.contains("/* TOBEFIX: unresolved name some_unknown_thing(no args)"), "got: {}", out);
        assert!(out.trim_end().ends_with("null"), "got: {}", out);
    }

    #[test]
    fn test_column_ref_package_var_shadows_same_name_zero_arg_function() {
        // PL/SQL shadowing: a declared package variable (not just local var) also
        // wins over a same-named sibling zero-arg procedure — package var lookup
        // must run before function registry lookup (Task 5 review 🟡 follow-up).
        let mut proc = empty_proc();
        proc.package_vars.insert(
            "fn_get_day".into(),
            crate::types::VarInfo {
                name: "fn_get_day".into(),
                java_type: "String".into(),
                sql_type: "varchar".into(),
                default_value: None,
                is_constant: false,
            },
        );
        proc.package_proc_params.insert("fnGetDay".into(), vec![vec![]]);
        assert_eq!(expr_to_java(&ogsql_parser::ast::Expr::ColumnRef(vec!["fn_get_day".into()]), &proc), "fnGetDay");
    }

    #[test]
    fn test_column_ref_underscore_normalization_prefers_declared_camel_var() {
        // A local var declared under its camelCase key ("fnGetDay") must still
        // shadow a same-named (snake_case-referenced) sibling zero-arg function
        // via the underscore-insensitive variable lookup (Task 5 review 🟡 follow-up).
        let mut proc = empty_proc();
        proc.local_vars.insert("fnGetDay".into(), "String".into());
        proc.package_proc_params.insert("fnGetDay".into(), vec![vec![]]);
        assert_eq!(expr_to_java(&ogsql_parser::ast::Expr::ColumnRef(vec!["fn_get_day".into()]), &proc), "fnGetDay");
    }

    #[test]
    fn test_coerce_for_type_wraps_localdate_expr_for_sql_date_target() {
        // #97: assigning a LocalDate-producing expression to a java.sql.Date
        // variable must wrap with java.sql.Date.valueOf(...), otherwise javac
        // reports 不兼容的类型.
        let proc = empty_proc();
        let input = "java.time.LocalDate.parse(\"2026-05-01\").withDayOfMonth(31)";
        let out = coerce_for_type(input, Some("java.sql.Date"), &proc);
        assert_eq!(out, format!("java.sql.Date.valueOf({})", input));
        // A plain LocalDate.now() must also be wrapped.
        let out2 = coerce_for_type("java.time.LocalDate.now()", Some("java.sql.Date"), &proc);
        assert_eq!(out2, "java.sql.Date.valueOf(java.time.LocalDate.now())");
        // An already-wrapped valueOf(...) must NOT be wrapped a second time.
        let out3 = coerce_for_type("java.sql.Date.valueOf(java.time.LocalDate.now())", Some("java.sql.Date"), &proc);
        assert_eq!(out3, "java.sql.Date.valueOf(java.time.LocalDate.now())");
    }

    #[test]
    fn test_coerce_for_type_preserves_tobefix_marker_terminator() {
        // Task 6 regression: an unresolved bare-name TOBEFIX marker must survive
        // coerce_for_type with its `*/` terminator intact. A dropped `/` leaves an
        // unterminated block comment that swallows the rest of the line (and the
        // null literal), producing non-compiling Java.
        let proc = empty_proc();
        let input = "/* TOBEFIX: unresolved name some_unknown_thing(no args) - pkg=?, caller=tests/regress/fixtures/x.sql:some_proc */ null";
        let out = coerce_for_type(input, Some("String"), &proc);
        assert!(out.contains("*/"), "TOBEFIX comment lost its `*/` terminator: {}", out);
        assert!(out.ends_with("null"), "TOBEFIX value must remain null: {}", out);
    }

    #[test]
    fn test_cross_pkg_ambiguity_falls_back_to_tobefix_with_candidates() {
        // Task 4/6 + #127: two packages defining the same method with the same
        // arity but DIFFERENT signatures is genuinely ambiguous — the
        // converter must NOT pick one silently. It falls back to a TOBEFIX
        // marker that lists each candidate's signature. (Identical signatures
        // now resolve to the first candidate — see
        // test_cross_pkg_identical_signatures_pick_first_with_note.)
        let mut proc = empty_proc();
        let entry = |svc: &str, pkg: &str, jt: &str| GlobalFnEntry {
            svc_var: svc.into(),
            package: pkg.into(),
            params: vec![crate::types::Parameter {
                name: "x".into(),
                java_type: jt.into(),
                sql_type: "varchar2".into(),
                mode: None,
                default_value: None,
            }],
            return_type: None,
            is_function: true,
            param_sig_types: Vec::new(),
        };
        proc.all_proc_params.insert(
            "getVal".into(),
            vec![entry("pkgAService", "pkg_a", "String"), entry("pkgBService", "pkg_b", "Long")],
        );
        let expr = ogsql_parser::ast::Expr::FunctionCall {
            name: vec!["get_val".into()],
            args: vec![ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String("s".into()))],
            distinct: false,
            over: None,
            filter: None,
            within_group: Vec::new(),
            separator: None,
            default: None,
            conversion_format: None,
            agg_from: None,
            builtin: None,
        };
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("TOBEFIX"), "ambiguous call must not resolve silently: {}", out);
        assert!(out.contains("pkgAService"), "candidate A must be listed: {}", out);
        assert!(out.contains("pkgBService"), "candidate B must be listed: {}", out);
    }

    #[test]
    fn test_qualified_call_to_unknown_package_falls_back_to_tobefix() {
        // Qualified `pkg.func(...)` where pkg is not among the sources must NOT emit
        // `{pkg}Service.m(...)` — that service is never generated nor injected, so the
        // Java does not compile. It must degrade to a TOBEFIX-marked `null` like the
        // unqualified unresolved path.
        let proc = empty_proc();
        let expr = ogsql_parser::ast::Expr::FunctionCall {
            name: vec!["pkg_not_in_sources".into(), "some_fn".into()],
            args: vec![],
            distinct: false,
            over: None,
            filter: None,
            within_group: Vec::new(),
            separator: None,
            default: None,
            conversion_format: None,
            agg_from: None,
            builtin: None,
        };
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("TOBEFIX"), "unknown qualified pkg must not emit a service call: {}", out);
        // #153: unresolved fn emits a compile-safe throwing stub, not `null`.
        assert!(out.contains("fluxgaussUnresolvedFn(\"some_fn\""), "got: {}", out);
        assert!(!out.contains("Service."), "must not reference a non-existent service: {}", out);
    }

    #[test]
    fn test_qualified_call_to_known_package_resolves_via_registry() {
        // Same qualified shape, but the package IS in the registry: the call must
        // resolve to the canonical svc_var from the GlobalFnEntry.
        let mut proc = empty_proc();
        proc.all_proc_params.insert(
            "fncComGetday".into(),
            vec![GlobalFnEntry {
                svc_var: "pkgCommonToolService".into(),
                package: "pkg_common_tool".into(),
                params: vec![],
                return_type: None,
                is_function: true,
                param_sig_types: Vec::new(),
            }],
        );
        let expr = ogsql_parser::ast::Expr::FunctionCall {
            name: vec!["pkg_common_tool".into(), "fnc_com_getday".into()],
            args: vec![],
            distinct: false,
            over: None,
            filter: None,
            within_group: Vec::new(),
            separator: None,
            default: None,
            conversion_format: None,
            agg_from: None,
            builtin: None,
        };
        let out = expr_to_java(&expr, &proc);
        assert_eq!(out, "pkgCommonToolService.fncComGetday()");
    }

    #[test]
    fn test_quote_literal_escapes_single_quotes() {
        // (#115 review #5): quote_literal(x) feeds a SQL string literal — a raw
        // single quote would break out of it (injection surface). Must escape.
        let proc = empty_proc();
        let expr = ogsql_parser::ast::Expr::FunctionCall {
            name: vec!["quote_literal".into()],
            args: vec![ogsql_parser::ast::Expr::ColumnRef(vec!["v_name".into()])],
            distinct: false,
            over: None,
            filter: None,
            within_group: Vec::new(),
            separator: None,
            default: None,
            conversion_format: None,
            agg_from: None,
            builtin: None,
        };
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains(".replace(\"'\", \"''\")"), "quote_literal must escape single quotes, got: {}", out);
    }

    fn cmp_expr(left: &str, op: &str, right_lit: i64) -> ogsql_parser::ast::Expr {
        ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec![left.into()])),
            op: op.into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(right_lit))),
        }
    }

    #[test]
    fn test_boxed_long_var_equals_int_literal_emits_long_literal() {
        // Objects.equals(Long, int) is always false — the literal must carry
        // the boxed type's suffix or every `v_flag = 0` branch is dead.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_flag".into(), "Long".into());
        let out = expr_to_java(&cmp_expr("v_flag", "=", 0), &proc);
        // Issue #192: `v_flag = 0` with NULL v_flag is UNKNOWN → null Boolean.
        assert_eq!(out, "((java.util.Objects.isNull(vFlag)) ? (Boolean) null : Boolean.valueOf(java.util.Objects.equals(vFlag, 0L)))");
    }

    #[test]
    fn test_boxed_integer_var_equals_int_literal_stays_plain() {
        let mut proc = empty_proc();
        proc.local_vars.insert("v_count".into(), "Integer".into());
        let out = expr_to_java(&cmp_expr("v_count", "=", 0), &proc);
        assert_eq!(out, "((java.util.Objects.isNull(vCount)) ? (Boolean) null : Boolean.valueOf(java.util.Objects.equals(vCount, 0)))");
    }

    #[test]
    fn test_boxed_double_and_float_vars_equals_int_literal() {
        let mut proc = empty_proc();
        proc.local_vars.insert("v_dbl".into(), "Double".into());
        proc.local_vars.insert("v_flt".into(), "Float".into());
        assert_eq!(
            expr_to_java(&cmp_expr("v_dbl", "=", 0), &proc),
            "((java.util.Objects.isNull(vDbl)) ? (Boolean) null : Boolean.valueOf(java.util.Objects.equals(vDbl, 0.0)))"
        );
        assert_eq!(
            expr_to_java(&cmp_expr("v_flt", "=", 0), &proc),
            "((java.util.Objects.isNull(vFlt)) ? (Boolean) null : Boolean.valueOf(java.util.Objects.equals(vFlt, 0.0f)))"
        );
    }

    #[test]
    fn test_boxed_long_var_not_equals_int_literal() {
        // `!=` must mirror `=`: null-safe AND type-correct (was `vFlag != 0`,
        // which unboxes → NPE on null and compares correctly only by accident).
        let mut proc = empty_proc();
        proc.local_vars.insert("v_flag".into(), "Long".into());
        let out = expr_to_java(&cmp_expr("v_flag", "!=", 1), &proc);
        assert_eq!(out, "((java.util.Objects.isNull(vFlag)) ? (Boolean) null : Boolean.valueOf(!java.util.Objects.equals(vFlag, 1L)))");
    }

    #[test]
    fn test_boxed_vars_same_kind_use_objects_equals() {
        // Two Long locals compared with `==` is reference equality — wrong for
        // values outside the Integer cache. Same-kind boxed pairs must use
        // Objects.equals / !Objects.equals.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_a".into(), "Long".into());
        proc.local_vars.insert("v_b".into(), "Long".into());
        let expr = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_a".into()])),
            op: "=".into(),
            right: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_b".into()])),
        };
        assert_eq!(
            expr_to_java(&expr, &proc),
            "((java.util.Objects.isNull(vA) || java.util.Objects.isNull(vB)) ? (Boolean) null : Boolean.valueOf(java.util.Objects.equals(vA, vB)))"
        );
        let expr = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_a".into()])),
            op: "<>".into(),
            right: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_b".into()])),
        };
        assert_eq!(
            expr_to_java(&expr, &proc),
            "((java.util.Objects.isNull(vA) || java.util.Objects.isNull(vB)) ? (Boolean) null : Boolean.valueOf(!java.util.Objects.equals(vA, vB)))"
        );
    }

    #[test]
    fn test_boxed_long_var_equals_literal_on_left() {
        let mut proc = empty_proc();
        proc.local_vars.insert("v_flag".into(), "Long".into());
        let expr = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(3))),
            op: "=".into(),
            right: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_flag".into()])),
        };
        assert_eq!(
            expr_to_java(&expr, &proc),
            "((java.util.Objects.isNull(vFlag)) ? (Boolean) null : Boolean.valueOf(java.util.Objects.equals(3L, vFlag)))"
        );
    }

    // ── Issue #124: PL/SQL collection lowering ──

    fn fc_expr(name: &[&str], args: Vec<ogsql_parser::ast::Expr>) -> ogsql_parser::ast::Expr {
        ogsql_parser::ast::Expr::FunctionCall {
            name: name.iter().map(|s| ogsql_parser::ast::Ident::new(*s)).collect(),
            args,
            distinct: false,
            over: None,
            filter: None,
            within_group: Vec::new(),
            separator: None,
            default: None,
            conversion_format: None,
            agg_from: None,
            builtin: None,
        }
    }

    fn col_expr(names: &[&str]) -> ogsql_parser::ast::Expr {
        ogsql_parser::ast::Expr::ColumnRef(names.iter().map(|s| ogsql_parser::ast::Ident::new(*s)).collect())
    }

    fn int_lit(n: i64) -> ogsql_parser::ast::Expr {
        ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(n))
    }

    #[test]
    fn test_collection_element_access_uses_one_based_get() {
        // `v_coll(3)` on a `List<Long>` var → bounds-guarded 1-based get.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_coll".into(), "java.util.List<Long>".into());
        let out = expr_to_java(&fc_expr(&["v_coll"], vec![int_lit(3)]), &proc);
        assert_eq!(out, "((3) >= 1 && (3) <= (vColl).size() ? vColl.get((int)(long)(3) - 1) : null)");
    }

    #[test]
    fn test_collection_element_access_via_package_var() {
        // Package-level collection vars resolve through package_vars too.
        let mut proc = empty_proc();
        proc.package_vars.insert(
            "g_coll".into(),
            crate::types::VarInfo {
                name: "g_coll".into(),
                java_type: "java.util.List<String>".into(),
                sql_type: "num_table".into(),
                default_value: None,
                is_constant: false,
            },
        );
        let out = expr_to_java(&fc_expr(&["g_coll"], vec![int_lit(1)]), &proc);
        assert_eq!(out, "((1) >= 1 && (1) <= (gColl).size() ? gColl.get((int)(long)(1) - 1) : null)");
    }

    #[test]
    fn test_collection_exists_next_prior_expr() {
        let mut proc = empty_proc();
        proc.local_vars.insert("v_coll".into(), "java.util.List<Long>".into());
        proc.local_vars.insert("v_i".into(), "Long".into());
        let out = expr_to_java(&fc_expr(&["v_coll", "exists"], vec![col_expr(&["v_i"])]), &proc);
        assert!(out.contains(".size()") && out.contains(">= 1"), "EXISTS must check bounds: {}", out);
        let out = expr_to_java(&fc_expr(&["v_coll", "next"], vec![col_expr(&["v_i"])]), &proc);
        assert!(out.contains("+ 1") && out.contains(".size()"), "NEXT(i) → i+1 or null: {}", out);
        let out = expr_to_java(&fc_expr(&["v_coll", "prior"], vec![col_expr(&["v_i"])]), &proc);
        assert!(out.contains("- 1"), "PRIOR(i) → i-1 or null: {}", out);
    }

    #[test]
    fn test_collection_first_last_count_attrs() {
        let mut proc = empty_proc();
        proc.local_vars.insert("v_coll".into(), "java.util.List<Long>".into());
        let out = expr_to_java(&col_expr(&["v_coll", "first"]), &proc);
        assert!(out.contains("isEmpty()") && out.contains("Long.valueOf(1)"), "FIRST: {}", out);
        let out = expr_to_java(&col_expr(&["v_coll", "last"]), &proc);
        assert!(out.contains("isEmpty()") && out.contains(".size()"), "LAST: {}", out);
        let out = expr_to_java(&col_expr(&["v_coll", "count"]), &proc);
        assert!(out.contains(".size()"), "COUNT: {}", out);
    }

    #[test]
    fn test_collection_methods_do_not_fire_on_non_list_vars() {
        // `v_map.DELETE`-style names on a record (Map) var must keep the
        // record field-access path, not the collection-method path.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_rec".into(), "Map<String, Object>".into());
        let out = expr_to_java(&col_expr(&["v_rec", "first"]), &proc);
        assert!(!out.contains("isEmpty()"), "record field access must not become collection FIRST: {}", out);
    }

    #[test]
    fn test_unary_minus_bigdecimal_uses_negate() {
        // Review #129 P1-4: `-v_amt` on a BigDecimal must emit .negate(),
        // not Java unary minus (which BigDecimal does not support).
        let mut proc = empty_proc();
        proc.local_vars.insert("v_amt".into(), "java.math.BigDecimal".into());
        let expr = ogsql_parser::ast::Expr::UnaryOp {
            op: "-".into(),
            expr: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_amt".into()])),
        };
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains(".negate()"), "BigDecimal unary minus must use negate(): {}", out);
        assert!(!out.starts_with("(-"), "no Java unary minus on BigDecimal: {}", out);
    }

    #[test]
    fn test_coerce_localdate_expr_to_sql_date() {
        // Review #129 P0-1: temporal lowering ends in `.toLocalDate()` (a
        // LocalDate) — assigning to java.sql.Date must wrap in Date.valueOf.
        let proc = empty_proc();
        let expr = "new java.sql.Date((new java.sql.Timestamp(System.currentTimeMillis())).getTime()).toLocalDate().plusMonths(Long.parseLong(String.valueOf(1)))";
        let out = coerce_for_type(expr, Some("java.sql.Date"), &proc);
        assert!(out.starts_with("java.sql.Date.valueOf("), "LocalDate expr must be wrapped: {}", out);
        assert!(out.ends_with(')'), "wrapped expr must close: {}", out);
    }

    #[test]
    fn test_expr_yields_localdate_structural() {
        // Review #129 §3-A: substring vetoes misfire — an expr containing
        // `java.sql.Date.valueOf(` can still yield LocalDate, and a bare
        // `.toLocalDate()` can be nested inside String.valueOf(...).
        assert!(expr_yields_localdate(
            "new java.sql.Date((vD).getTime()).toLocalDate().plusMonths(Long.parseLong(String.valueOf(1)))"
        ));
        assert!(expr_yields_localdate(
            "new java.sql.Date((vD).getTime()).toLocalDate().withDayOfMonth(new java.sql.Date((vD).getTime()).toLocalDate().lengthOfMonth())"
        ));
        assert!(expr_yields_localdate("x.toLocalDate()"));
        assert!(!expr_yields_localdate("String.valueOf(x.toLocalDate())"));
        assert!(!expr_yields_localdate("x.toLocalDate().toString()"));
        assert!(!expr_yields_localdate("new java.sql.Timestamp(System.currentTimeMillis())"));
        assert!(!expr_yields_localdate("vD"));
    }

    #[test]
    fn test_localdate_operand_to_ts_wraps_only_localdate() {
        let localdate = "new java.sql.Date((vD).getTime()).toLocalDate().plusMonths(1L)";
        let wrapped = localdate_operand_to_ts(localdate);
        assert!(wrapped.starts_with("new java.sql.Timestamp(java.sql.Date.valueOf("), "got: {}", wrapped);
        // Already-Date exprs and non-localdate exprs pass through.
        assert_eq!(localdate_operand_to_ts("vD"), "vD");
        assert_eq!(
            localdate_operand_to_ts("new java.sql.Timestamp(System.currentTimeMillis())"),
            "new java.sql.Timestamp(System.currentTimeMillis())"
        );
        assert_eq!(localdate_operand_to_ts("String.valueOf(x.toLocalDate())"), "String.valueOf(x.toLocalDate())");
    }

    #[test]
    fn test_field_access_on_scalar_collection_elem_degrades() {
        // Review #129 §4.3: `v_tab(1).child_flag` on `List<Long>` must NOT
        // emit `.getOrDefault` on a Long (javac: cannot find symbol) —
        // degrade to a TOBEFIX null instead.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_tab".into(), "java.util.List<Long>".into());
        let expr = ogsql_parser::ast::Expr::FieldAccess {
            object: Box::new(fc_expr(&["v_tab"], vec![int_lit(1)])),
            field: "child_flag".into(),
        };
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("TOBEFIX"), "scalar elem field read must degrade: {}", out);
        assert!(!out.contains("getOrDefault"), "must not emit Map read on Long: {}", out);
    }

    #[test]
    fn test_field_access_on_map_collection_elem_emits_map_read() {
        // `v_rectab(1).item_id` on `List<Map<String,Object>>` keeps the
        // getOrDefault lowering (element IS a record map).
        let mut proc = empty_proc();
        proc.local_vars.insert("v_rectab".into(), "java.util.List<Map<String, Object>>".into());
        let expr = ogsql_parser::ast::Expr::FieldAccess {
            object: Box::new(fc_expr(&["v_rectab"], vec![int_lit(1)])),
            field: "item_id".into(),
        };
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("getOrDefault(\"itemId\""), "map elem field read: {}", out);
        assert!(!out.contains("TOBEFIX"), "{}", out);
    }

    #[test]
    fn test_field_access_on_object_collection_elem_casts() {
        // `List<Object>`/`List<?>` elements need an explicit Map cast or
        // `.getOrDefault` does not compile on Object.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_any".into(), "java.util.List<Object>".into());
        let expr = ogsql_parser::ast::Expr::FieldAccess {
            object: Box::new(fc_expr(&["v_any"], vec![int_lit(1)])),
            field: "item_id".into(),
        };
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("(java.util.Map<String, Object>)"), "object elem needs cast: {}", out);
    }

    #[test]
    fn test_replace_with_get_args_null_short_circuits() {
        // Review #129 S2: `REPLACE(s, coll(i), r)` must NULL-short-circuit
        // (PL/SQL semantics) instead of `String.valueOf(null)` → "null".
        let mut proc = empty_proc();
        proc.local_vars.insert("v_content".into(), "String".into());
        proc.local_vars.insert("v_old_char_list".into(), "Object".into());
        proc.local_vars.insert("v_i".into(), "Long".into());
        let coll_read = fc_expr(&["v_old_char_list"], vec![col_expr(&["v_i"])]);
        let expr = fc_expr(
            &["replace"],
            vec![
                col_expr(&["v_content"]),
                coll_read,
                ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String("X".into())),
            ],
        );
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("== null ? null :"), "REPLACE must NULL-guard: {}", out);
        assert!(
            out.contains("String.valueOf(((java.util.List<?>) vOldCharList).get("),
            "get arg must be String.valueOf'd: {}",
            out
        );
        assert!(!out.contains("replace(String.valueOf(null)"), "must not stringify null: {}", out);
    }

    // ── Issue #127: cross-package disambiguation ──

    #[test]
    fn test_cross_pkg_identical_signatures_pick_first_with_note() {
        // #127: BIGFUND.fnc_com_getday (schema-level) and
        // PKG_UTIL_RATE.fnc_com_getday (package-level) share an identical
        // signature — the call is compilable either way, so pick the first
        // candidate and annotate the ambiguity instead of TOBEFIX null.
        let mut proc = empty_proc();
        let entry = |svc: &str, pkg: &str| GlobalFnEntry {
            svc_var: svc.into(),
            package: pkg.into(),
            params: vec![crate::types::Parameter {
                name: "p_d".into(),
                java_type: "java.sql.Date".into(),
                sql_type: "date".into(),
                mode: None,
                default_value: None,
            }],
            return_type: Some("Long".into()),
            is_function: true,
            param_sig_types: Vec::new(),
        };
        proc.all_proc_params.insert(
            "fncComGetday".into(),
            vec![entry("bigfundService", "bigfund"), entry("pkgUtilRateService", "pkg_util_rate")],
        );
        proc.local_vars.insert("v_d".into(), "java.sql.Date".into());
        let expr = fc_expr(&["fnc_com_getday"], vec![col_expr(&["v_d"])]);
        let out = expr_to_java(&expr, &proc);
        assert!(
            out.contains("bigfundService.fncComGetday("),
            "identical signatures resolve to first candidate: {}",
            out
        );
        assert!(out.contains("ambiguous"), "choice must be annotated: {}", out);
        assert!(!out.contains("TOBEFIX"), "identical signatures must not degrade: {}", out);
    }

    #[test]
    fn test_cross_pkg_differing_signatures_stay_tobefix_with_sigs() {
        // Differing signatures remain ambiguous: TOBEFIX marker must list
        // each candidate's signature, not just the service name.
        let mut proc = empty_proc();
        let entry = |svc: &str, pkg: &str, jt: &str| GlobalFnEntry {
            svc_var: svc.into(),
            package: pkg.into(),
            params: vec![crate::types::Parameter {
                name: "x".into(),
                java_type: jt.into(),
                sql_type: "varchar2".into(),
                mode: None,
                default_value: None,
            }],
            return_type: None,
            is_function: true,
            param_sig_types: Vec::new(),
        };
        proc.all_proc_params.insert(
            "getVal".into(),
            vec![entry("pkgAService", "pkg_a", "String"), entry("pkgBService", "pkg_b", "Long")],
        );
        let expr = fc_expr(&["get_val"], vec![col_expr(&["v_x"])]);
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("TOBEFIX"), "differing signatures must stay unresolved: {}", out);
        assert!(out.contains("pkgAService"), "candidate A listed: {}", out);
        assert!(out.contains("pkgBService"), "candidate B listed: {}", out);
        assert!(out.contains("String"), "signature detail included: {}", out);
    }

    // ── Issue #128-3: temporal lowering must not round-trip through String ──

    #[test]
    fn test_add_months_on_timestamp_never_string_parses() {
        // ADD_MONTHS(SYSDATE, 1): SYSDATE lowers to java.sql.Timestamp;
        // LocalDate.parse(String.valueOf(ts)) throws at runtime.
        let proc = empty_proc();
        let expr = fc_expr(&["add_months"], vec![fc_expr(&["sysdate"], vec![]), int_lit(1)]);
        let out = expr_to_java(&expr, &proc);
        assert!(
            !out.contains("LocalDate.parse(String.valueOf"),
            "temporal arg must not go through String.valueOf→parse: {}",
            out
        );
        assert!(out.contains("getTime()"), "expected Timestamp→Date via getTime(): {}", out);
    }

    #[test]
    fn test_last_day_on_timestamp_never_string_parses() {
        let mut proc = empty_proc();
        proc.local_vars.insert("v_ts".into(), "java.sql.Timestamp".into());
        let expr = fc_expr(&["last_day"], vec![col_expr(&["v_ts"])]);
        let out = expr_to_java(&expr, &proc);
        assert!(!out.contains("LocalDate.parse(String.valueOf"), "Timestamp local must not string-parse: {}", out);
    }

    // ── composite_type_shims: parallel-list record fields ──

    fn shim_fields() -> std::collections::HashMap<String, String> {
        let mut f = std::collections::HashMap::new();
        f.insert("k".to_string(), "java.util.List<String>".to_string());
        f.insert("v".to_string(), "java.util.List<String>".to_string());
        f
    }

    fn shim_proc() -> ProcedureInfo {
        let mut proc = empty_proc();
        // m: IN OUT map_object param (AtomicReference-backed)
        proc.parameters.push(crate::types::Parameter {
            name: "m".into(),
            java_type: "Object".into(),
            sql_type: "bigfund.map_object".into(),
            mode: Some(crate::types::ParamMode::InOut),
            default_value: None,
        });
        proc.param_rowtype_fields.insert("m".into(), shim_fields());
        // pm: IN map_object param (plain Map)
        proc.parameters.push(crate::types::Parameter {
            name: "pm".into(),
            java_type: "Map<String, Object>".into(),
            sql_type: "map_object".into(),
            mode: Some(crate::types::ParamMode::In),
            default_value: None,
        });
        proc.param_rowtype_fields.insert("pm".into(), shim_fields());
        // scalar params/locals referenced by the shim bodies
        proc.parameters.push(crate::types::Parameter {
            name: "k".into(),
            java_type: "String".into(),
            sql_type: "varchar2".into(),
            mode: Some(crate::types::ParamMode::In),
            default_value: None,
        });
        proc.local_vars.insert("i".into(), "Integer".into());
        // r: local map_object var
        proc.local_vars.insert("r".into(), "Map<String, Object>".into());
        proc.rowtype_field_types.insert("r".into(), shim_fields());
        proc
    }

    fn plvar(parts: &[&str]) -> ogsql_parser::ast::Expr {
        ogsql_parser::ast::Expr::PlVariable(parts.iter().map(|s| ogsql_parser::ast::Ident::new(*s)).collect())
    }

    #[test]
    fn test_shim_field_concat_assign_appends_to_parallel_list() {
        // ad_item: `m.k := m.k || k` → ((List) map.computeIfAbsent("k",...)).add(k)
        let proc = shim_proc();
        let target = plvar(&["m", "k"]);
        let value = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(plvar(&["m", "k"])),
            op: "||".into(),
            right: Box::new(plvar(&["k"])),
        };
        let out = assignment_to_java(&target, &value, &proc);
        assert!(
            out.contains("computeIfAbsent(\"k\", _k -> new java.util.ArrayList<String>())).add(k)"),
            "concat-assign must append to the parallel list, got: {}",
            out
        );
        assert!(!out.contains("StrUtil.concat"), "must not string-concat a list field: {}", out);
    }

    #[test]
    fn test_shim_field_empty_array_assign_reseats_list() {
        // `r.k := '{}'::text[]` → r.put("k", new ArrayList<String>())
        let proc = shim_proc();
        let target = plvar(&["r", "k"]);
        let value = ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String("{}".into()));
        let out = assignment_to_java(&target, &value, &proc);
        assert_eq!(out, "r.put(\"k\", new java.util.ArrayList<String>());");
    }

    #[test]
    fn test_shim_field_concat_empty_array_operand_is_noop() {
        // Review P2-G: `m.k := m.k || '{}'` appends zero elements — must NOT
        // reseat the list (the old rendered-string check on "\"{}\"" wiped it).
        let proc = shim_proc();
        let target = plvar(&["m", "k"]);
        let mk_concat = |right: ogsql_parser::ast::Expr| ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(plvar(&["m", "k"])),
            op: "||".into(),
            right: Box::new(right),
        };
        // Plain '{}' literal.
        let out = assignment_to_java(
            &target,
            &mk_concat(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String("{}".into()))),
            &proc,
        );
        assert!(out.contains("no-op"), "append of '{{}}' must be a no-op, got: {}", out);
        assert!(!out.contains("new java.util.ArrayList"), "must not reseat the list: {}", out);
        // Cast variant `'{}'::text[]`.
        let cast = ogsql_parser::ast::Expr::TypeCast {
            expr: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String("{}".into()))),
            type_name: ogsql_parser::ast::DataType::Text,
            default: None,
            format: None,
        };
        let out2 = assignment_to_java(&target, &mk_concat(cast), &proc);
        assert!(out2.contains("no-op"), "cast '{{}}' append must be a no-op, got: {}", out2);
    }

    #[test]
    fn test_shim_field_nonempty_concat_still_appends() {
        // Guard against over-filtering: `m.k || k` still appends.
        let proc = shim_proc();
        let target = plvar(&["m", "k"]);
        let value = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(plvar(&["m", "k"])),
            op: "||".into(),
            right: Box::new(plvar(&["k"])),
        };
        let out = assignment_to_java(&target, &value, &proc);
        assert!(out.contains(".add(k)"), "non-empty concat must append, got: {}", out);
    }

    #[test]
    fn test_shim_field_read_casts_to_typed_list() {
        // `pm.k` read → ((java.util.List<String>) pm.getOrDefault/get(...))
        let proc = shim_proc();
        let out = expr_to_java(&plvar(&["pm", "k"]), &proc);
        assert!(
            out.starts_with("((java.util.List<String>)"),
            "list field read must be cast to the typed list, got: {}",
            out
        );
    }

    #[test]
    fn test_shim_subscript_is_one_based() {
        // `pm.v[i]` → typed list .get(<coll_idx> - 1); the index goes
        // through coll_idx_java which null-guards may-be-null operands
        // (issue #192 round 3) — `i` is unresolved here so it guards.
        let proc = shim_proc();
        let sub = ogsql_parser::ast::Expr::Subscript {
            object: Box::new(plvar(&["pm", "v"])),
            lower: Some(Box::new(plvar(&["i"]))),
            upper: None,
            is_slice: false,
        };
        let out = expr_to_java(&sub, &proc);
        assert!(
            out.contains(".get((java.util.Objects.isNull(i) ? 0 : (int)(long)(i)) - 1)"),
            "1-based subscript expected, got: {}",
            out
        );
    }

    #[test]
    fn test_array_position_lowers_to_null_safe_indexof() {
        let proc = shim_proc();
        let call = fc_expr(&["array_position"], vec![plvar(&["pm", "k"]), plvar(&["k"])]);
        let out = expr_to_java(&call, &proc);
        assert!(out.contains("indexOf"), "array_position must lower to indexOf, got: {}", out);
        assert!(out.contains("orElse(null)"), "missing key must yield NULL, got: {}", out);
    }

    #[test]
    fn test_is_null_on_primitive_param_folds_to_false() {
        // `p_amount` is emitted as primitive `long` — `pAmount == null` cannot
        // compile, so IS NULL folds to false / IS NOT NULL to true.
        let mut proc = empty_proc();
        proc.parameters.push(crate::types::Parameter {
            name: "p_amount".into(),
            java_type: "Long".into(),
            sql_type: "number".into(),
            mode: Some(crate::types::ParamMode::In),
            default_value: None,
        });
        let col = || Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["p_amount".into()]));
        let is_null = ogsql_parser::ast::Expr::IsNull { expr: col(), negated: false };
        assert_eq!(expr_to_java(&is_null, &proc), "false");
        let is_not_null = ogsql_parser::ast::Expr::IsNull { expr: col(), negated: true };
        assert_eq!(expr_to_java(&is_not_null, &proc), "true");
    }

    #[test]
    fn test_is_null_on_is_null_sentinel_param_keeps_comparison() {
        // Review P3-I: `p_amount IS NULL` is the PL "argument not passed"
        // sentinel — the param stays boxed in the signature, so the check
        // must NOT be folded to `false`.
        let mut proc = empty_proc();
        proc.sql_text = "IF p_amount IS NULL THEN RETURN; END IF;".into();
        proc.parameters.push(crate::types::Parameter {
            name: "p_amount".into(),
            java_type: "Long".into(),
            sql_type: "number".into(),
            mode: Some(crate::types::ParamMode::In),
            default_value: None,
        });
        let expr = ogsql_parser::ast::Expr::IsNull {
            expr: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["p_amount".into()])),
            negated: false,
        };
        assert_eq!(expr_to_java(&expr, &proc), "pAmount == null");
    }

    #[test]
    fn test_is_null_on_boxed_local_still_emits_comparison() {
        // Local vars stay boxed (`Long`), so `== null` remains valid Java.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_amount".into(), "Long".into());
        let expr = ogsql_parser::ast::Expr::IsNull {
            expr: Box::new(ogsql_parser::ast::Expr::ColumnRef(vec!["v_amount".into()])),
            negated: false,
        };
        assert_eq!(expr_to_java(&expr, &proc), "vAmount == null");
    }

    #[test]
    fn test_out_param_long_set_negative_literal_gets_l_suffix() {
        // `v_flag := -1` on an OUT Long param must emit `.set((-1L))` — a bare
        // int literal cannot widen+box to Long in one invocation step.
        let mut proc = empty_proc();
        proc.parameters.push(crate::types::Parameter {
            name: "v_flag".into(),
            java_type: "Long".into(),
            sql_type: "number".into(),
            mode: Some(crate::types::ParamMode::Out),
            default_value: None,
        });
        let target = plvar(&["v_flag"]);
        let value = ogsql_parser::ast::Expr::UnaryOp {
            op: "-".into(),
            expr: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(1))),
        };
        let out = assignment_to_java(&target, &value, &proc);
        assert!(out.contains(".set((-1L))"), "expected long literal in .set(), got: {}", out);
    }

    #[test]
    fn test_optional_operand_unwraps_in_arithmetic() {
        // Review P1-F: array_position/array_length yield Optional...orElse(null)
        // — arithmetic must unwrap to long, not cast the Optional to Number.
        let proc = shim_proc();
        let call = fc_expr(&["array_position"], vec![plvar(&["pm", "k"]), plvar(&["k"])]);
        let expr = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(call),
            op: "+".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(1))),
        };
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains(".map(Number::longValue).orElse(0L) + 1"), "got: {}", out);
        assert!(!out.contains("(Number) (java.util.Optional"), "Optional must not be Number-cast: {}", out);

        let call2 = fc_expr(
            &["array_length"],
            vec![plvar(&["pm", "k"]), ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(1))],
        );
        let expr2 = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(call2),
            op: "*".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(2))),
        };
        let out2 = expr_to_java(&expr2, &proc);
        assert!(out2.contains(".map(Number::longValue).orElse(0L) * 2"), "got: {}", out2);

        // Comparison operand unwraps the same way.
        let call3 = fc_expr(&["array_position"], vec![plvar(&["pm", "k"]), plvar(&["k"])]);
        let expr3 = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(call3),
            op: ">".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(0))),
        };
        let out3 = expr_to_java(&expr3, &proc);
        assert!(out3.contains(".map(Number::longValue).orElse(0L) > 0"), "got: {}", out3);
    }

    #[test]
    fn test_optional_coercion_preserves_null_for_boxed_targets() {
        // `v := array_position(...)` into Long/BigDecimal must keep SQL NULL —
        // orElse(null) on the mapped Optional, not orElse(0L).
        let opt = "java.util.Optional.ofNullable(x).map(__i -> __i + 1).orElse(null)";
        let long_out = coerce_for_type(opt, Some("Long"), &empty_proc());
        assert!(long_out.ends_with(".map(Number::longValue).orElse(null)"), "got: {}", long_out);
        let bd_out = coerce_for_type(opt, Some("java.math.BigDecimal"), &empty_proc());
        assert!(
            bd_out.contains("BigDecimal.valueOf(__n.longValue())") && bd_out.ends_with("orElse(null)"),
            "got: {}",
            bd_out
        );
        // Primitive long target defaults NULL to 0L (cannot be null).
        let prim = coerce_for_type(opt, Some("long"), &empty_proc());
        assert!(prim.ends_with(".map(Number::longValue).orElse(0L)"), "got: {}", prim);
        // Integer targets unwrap via intValue; the " + " inside the Optional's
        // own map lambda must not trigger the arithmetic passthrough arm.
        let int_out = coerce_for_type(opt, Some("Integer"), &empty_proc());
        assert!(int_out.ends_with(".map(Number::intValue).orElse(null)"), "got: {}", int_out);
        let int_prim = coerce_for_type(opt, Some("int"), &empty_proc());
        assert!(int_prim.ends_with(".map(Number::intValue).orElse(0)"), "got: {}", int_prim);
        // Function-arg coercion to Long behaves identically.
        let arg_out = coerce_arg_to_type(opt, "Long", &empty_proc());
        assert!(arg_out.ends_with(".map(Number::longValue).orElse(null)"), "got: {}", arg_out);
    }

    #[test]
    fn test_safe_long_value_parenthesizes_cast_operand() {
        // `(Number) a.get("x") + 1` parses as `((Number) a.get("x")) + 1` —
        // Number + int is a compile error. The cast must cover the sum.
        let out = safe_long_value("m.get(\"x\") + 1");
        assert!(out.contains("(Number) (m.get(\"x\") + 1)"), "got: {}", out);
    }

    fn param(name: &str, java_type: &str, default: Option<&str>) -> crate::types::Parameter {
        crate::types::Parameter {
            name: name.into(),
            java_type: java_type.into(),
            sql_type: "number".into(),
            mode: Some(crate::types::ParamMode::In),
            default_value: default.map(|s| s.to_string()),
        }
    }

    #[test]
    fn test_issue136_default_padding_matrix() {
        // Primitive-narrowed params must never be padded with `null`.
        assert_eq!(default_padding_for_param(&param("p_a", "long", Some("0"))), "0L");
        assert_eq!(default_padding_for_param(&param("p_b", "Long", Some("null"))), "null");
        assert_eq!(default_padding_for_param(&param("p_c", "long", Some("0"))), "0L");
        assert_eq!(default_padding_for_param(&param("p_d", "long", None)), "0L");
        assert_eq!(default_padding_for_param(&param("p_e", "int", None)), "0");
        assert_eq!(default_padding_for_param(&param("p_f", "boolean", None)), "false");
        assert_eq!(default_padding_for_param(&param("p_g", "String", None)), "null");
        let mut sp = param("p_h", "String", Some("''"));
        sp.sql_type = "varchar2".into();
        assert_eq!(default_padding_for_param(&sp), "\"\"");
        let mut op = param("p_i", "String", None);
        op.mode = Some(crate::types::ParamMode::Out);
        assert!(default_padding_for_param(&op).contains("AtomicReference"));
    }

    #[test]
    fn test_issue136_self_call_pads_defaults_by_param_type() {
        // fnc_calc(1) against (p_a long DEFAULT 0, p_b Long DEFAULT NULL,
        // p_c long DEFAULT 0) must emit `this.fncCalc(1, null, 0L)` — the old
        // unconditional `null` padding did not compile against `long`.
        let mut proc = empty_proc();
        proc.package_proc_params.insert(
            "fncCalc".into(),
            vec![vec![
                param("p_a", "long", Some("0")),
                param("p_b", "Long", Some("null")),
                param("p_c", "long", Some("0")),
            ]],
        );
        proc.package_proc_returns.insert("fncCalc".into(), vec![Some("Long".into())]);
        let expr = fc_expr(&["fnc_calc"], vec![int_lit(1)]);
        let out = expr_to_java(&expr, &proc);
        assert_eq!(out, "this.fncCalc(1, null, 0L)");
    }

    #[test]
    fn test_issue136_primitive_param_null_compare_folds() {
        // Issue #136 batch-4 F5: `p != NULL` is SQL UNKNOWN for EVERY
        // operand — both `=` and `!=` fold to `false` (IF does not run).
        // Batch-1 folded `!=` to `true`, which was semantically wrong.
        let mut proc = empty_proc();
        proc.parameters.push(param("p_value", "long", None));
        proc.parameters.push(param("p_opt", "Long", Some("null")));
        let ne = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(col_expr(&["p_value"])),
            op: "!=".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Null)),
        };
        assert_eq!(expr_to_java(&ne, &proc), "false");
        let eq = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(col_expr(&["p_value"])),
            op: "=".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Null)),
        };
        assert_eq!(expr_to_java(&eq, &proc), "false");
        // Boxed param: `p_opt != NULL` is UNKNOWN too — folds to `false`
        // (SQL semantics), not a Java `pOpt != null` check.
        let boxed_ne = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(col_expr(&["p_opt"])),
            op: "!=".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Null)),
        };
        assert_eq!(expr_to_java(&boxed_ne, &proc), "false");
        // `IS NOT NULL` is a real null check — unaffected by the fold.
        let is_not = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(col_expr(&["p_opt"])),
            op: "IS NOT".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Null)),
        };
        let out = expr_to_java(&is_not, &proc);
        assert!(out.contains("!="), "IS NOT NULL must stay a real check: {}", out);
    }

    #[test]
    fn test_issue136b4_null_comparison_folds_false_and_keeps_marker() {
        // Ordering vs NULL is UNKNOWN too; a TOBEFIX operand keeps its
        // diagnostic marker in the folded result.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_x".into(), "Long".into());
        let gt = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(col_expr(&["v_x"])),
            op: ">".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Null)),
        };
        assert_eq!(expr_to_java(&gt, &proc), "false");
        // Unresolved operand + NULL: marker survives the fold.
        let ne_tobefix = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(col_expr(&["no_such_var"])),
            op: "!=".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Null)),
        };
        let out = expr_to_java(&ne_tobefix, &proc);
        assert!(out.contains("TOBEFIX") && out.ends_with("false"), "got: {}", out);
    }

    #[test]
    fn test_issue136b4_nvl_boxed_long_keeps_null_branch() {
        // NVL/COALESCE on a boxed Long param keeps the real ternary null
        // branch (batch-1 emitted `Long.valueOf(p)` which dropped NULL
        // handling); the integer else literal aligns to `3600L`.
        let mut proc = empty_proc();
        proc.parameters.push(param("p_value", "Long", None));
        proc.sql_text = "v := NVL(p_value, 3600);".into();
        let expr = fc_expr(&["nvl"], vec![col_expr(&["p_value"]), int_lit(3600)]);
        let out = expr_to_java(&expr, &proc);
        assert_eq!(out, "(pValue != null ? pValue : 3600L)");
    }

    #[test]
    fn test_issue136_cross_pkg_relaxed_arity_pads_default() {
        // pkg_g_target.fnc_with_defaults('a','b') against a 3-param callee
        // whose p_c has DEFAULT '' resolves via the >= arity fallback and
        // pads `""` — strict equality used to drop every candidate.
        let mut proc = empty_proc();
        proc.package = "pkg_g_caller".into();
        proc.all_proc_params.insert(
            "fncWithDefaults".into(),
            vec![GlobalFnEntry {
                svc_var: "gTargetService".into(),
                package: "pkg_g_target".into(),
                params: vec![
                    param("p_a", "String", None),
                    param("p_b", "String", Some("null")),
                    param("p_c", "String", Some("''")),
                ],
                return_type: Some("String".into()),
                is_function: true,
                param_sig_types: Vec::new(),
            }],
        );
        let expr = fc_expr(
            &["pkg_g_target", "fnc_with_defaults"],
            vec![
                ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String("a".into())),
                ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String("b".into())),
            ],
        );
        let out = expr_to_java(&expr, &proc);
        assert_eq!(out, "gTargetService.fncWithDefaults(\"a\", \"b\", \"\")");
    }

    #[test]
    fn test_issue136b_refcursor_out_residual_assign_is_comment() {
        // `p_result := NULL` inside the exception branch of a proc whose
        // refcursor OUT param was promoted to a List return — the variable no
        // longer exists in the signature, so `.set()` must not be emitted.
        let mut proc = empty_proc();
        proc.parameters.push(crate::types::Parameter {
            name: "p_result".into(),
            java_type: "Object".into(),
            sql_type: "refcursor".into(),
            mode: Some(crate::types::ParamMode::Out),
            default_value: None,
        });
        let target = ogsql_parser::ast::Expr::PlVariable(vec!["p_result".into()]);
        let value = ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Null);
        let out = assignment_to_java(&target, &value, &proc);
        assert!(out.starts_with("//"), "residual refcursor assign must be a comment, got: {}", out);
        assert!(out.contains("p_result"), "comment must name the variable: {}", out);
        assert!(!out.contains(".set("), "must not emit .set() on removed var: {}", out);
    }

    #[test]
    fn test_issue136_self_call_bigdecimal_coercion_uses_return_type() {
        // `v_result := fnc_calc(1)` where the sibling returns Long but the
        // target is BigDecimal: valueOf, not a blind (BigDecimal) cast.
        let mut proc = empty_proc();
        proc.package_proc_params.insert("fncCalc".into(), vec![vec![param("p_a", "long", Some("0"))]]);
        proc.package_proc_returns.insert("fncCalc".into(), vec![Some("Long".into())]);
        let call = expr_to_java(&fc_expr(&["fnc_calc"], vec![int_lit(1)]), &proc);
        assert_eq!(call, "this.fncCalc(1)");
        let out = coerce_for_type(&call, Some("java.math.BigDecimal"), &proc);
        assert_eq!(out, "java.math.BigDecimal.valueOf(this.fncCalc(1))");
    }

    #[test]
    fn test_issue136e_collection_type_constructor_emits_typed_list() {
        // `v_nums := t_num_table()` — `TYPE t_num_table IS TABLE OF NUMBER`
        // is a collection constructor, not a function: emit a typed list.
        let mut proc = empty_proc();
        proc.custom_types.insert(
            "t_num_table".into(),
            crate::types::CustomTypeInfo {
                fields: Vec::new(),
                field_sql_types: Vec::new(),
                is_record: false,
                elem_java_type: Some("Long".into()),
            },
        );
        let out = expr_to_java(&fc_expr(&["t_num_table"], Vec::new()), &proc);
        assert_eq!(out, "new java.util.ArrayList<Long>()");
        // Record types are NOT collection constructors — unchanged path.
        proc.custom_types.insert(
            "t_item".into(),
            crate::types::CustomTypeInfo {
                fields: vec![("item_count".into(), "Long".into())],
                field_sql_types: Vec::new(),
                is_record: true,
                elem_java_type: None,
            },
        );
        let rec = expr_to_java(&fc_expr(&["t_item"], Vec::new()), &proc);
        assert!(rec.contains("TOBEFIX"), "record ctor must stay unresolved: {}", rec);
    }

    #[test]
    fn test_issue136e_builtin_xml_package_call_is_tobefix() {
        // `DBE_XMLDOM.GETCHILDNODES(p_node)` inside PKG_XMLDOM: the builtin
        // prefix must win over the self-call `ends_with` suffix match —
        // `this.getchildnodes` does not exist and would not compile.
        let mut proc = empty_proc();
        proc.package = "pkg_xmldom".into();
        let expr = fc_expr(&["DBE_XMLDOM", "GETCHILDNODES"], vec![col_expr(&["p_node"])]);
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("TOBEFIX"), "got: {}", out);
        // #153: unresolved fn emits a compile-safe throwing stub, not `null`.
        assert!(out.contains("fluxgaussUnresolvedFn(\"GETCHILDNODES\""), "got: {}", out);
        assert!(!out.contains("this.getchildnodes"), "must not emit phantom self-call: {}", out);
    }

    #[test]
    fn test_issue136d_string_call_return_to_long_parses() {
        // `v_count := fnc_text('1')` — fncText returns String; `(Number)` cast
        // cannot compile, route through Long.parseLong(String.valueOf(..)).
        let mut proc = empty_proc();
        proc.package_proc_params.insert("fncText".into(), vec![vec![param("p_value", "String", None)]]);
        proc.package_proc_returns.insert("fncText".into(), vec![Some("String".into())]);
        let call = expr_to_java(
            &fc_expr(
                &["fnc_text"],
                vec![ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String("1".into()))],
            ),
            &proc,
        );
        assert_eq!(call, "this.fncText(\"1\")");
        let out = coerce_for_type(&call, Some("Long"), &proc);
        assert_eq!(out, "_toLong(this.fncText(\"1\"))");
    }

    #[test]
    fn test_issue136d_numeric_arg_into_string_param_wraps() {
        // `fnc_text(1)` — a bare int literal cannot widen to String; the
        // implicit conversion becomes String.valueOf(1).
        assert_eq!(coerce_arg_to_type("1", "String", &empty_proc()), "String.valueOf(1)");
        let mut proc = empty_proc();
        proc.package_proc_params.insert("fncText".into(), vec![vec![param("p_value", "String", None)]]);
        proc.package_proc_returns.insert("fncText".into(), vec![Some("String".into())]);
        let out = expr_to_java(&fc_expr(&["fnc_text"], vec![int_lit(1)]), &proc);
        assert_eq!(out, "this.fncText(String.valueOf(1))");
    }

    #[test]
    fn test_issue136e_range_for_bound_coercion() {
        // `FOR v_i IN 1 .. v_item.item_count` with `Long v_i`: the record-field
        // read yields Object (null-safe long) and the literal needs an L.
        assert_eq!(coerce_range_for_bound("1", "Long"), "1L");
        assert_eq!(coerce_range_for_bound("10", "int"), "10");
        let bound = coerce_range_for_bound("vItem.getOrDefault(\"itemCount\", vItem.get(\"item_count\"))", "Long");
        assert!(bound.contains("orElse(0L)"), "got: {}", bound);
        assert!(bound.contains("(Number)"), "got: {}", bound);
    }

    fn out_param(name: &str, java_type: &str, sql_type: &str) -> crate::types::Parameter {
        crate::types::Parameter {
            name: name.into(),
            java_type: java_type.into(),
            sql_type: sql_type.into(),
            mode: Some(crate::types::ParamMode::Out),
            default_value: None,
        }
    }

    #[test]
    fn test_issue136b4_self_call_skips_refcursor_out_param() {
        // `fn_c(p_a, p_cur OUT refcursor)` — the Java signature drops p_cur,
        // so `fn_c(1, cur)` must emit `this.fnC(1)`, not `this.fnC(1, cur)`
        // ("required 1 found 2" over-padding, issue #136 batch-4 F2).
        let mut proc = empty_proc();
        proc.package_proc_params
            .insert("fnC".into(), vec![vec![param("p_a", "long", None), out_param("p_cur", "Object", "refcursor")]]);
        proc.package_proc_returns.insert("fnC".into(), vec![None]);
        let expr = fc_expr(&["fn_c"], vec![int_lit(1), col_expr(&["cur"])]);
        let out = expr_to_java(&expr, &proc);
        assert_eq!(out, "this.fnC(1)");
    }

    #[test]
    fn test_issue136b4_cross_pkg_call_skips_refcursor_out_param() {
        // Same skip through emit_cross_pkg_call: callee params
        // (p_a long, p_cur OUT refcursor) → `otherService.fnC(1)`.
        let proc = empty_proc();
        let callee_params = vec![param("p_a", "long", None), out_param("p_cur", "Object", "refcursor")];
        let out =
            emit_cross_pkg_call("otherService", "fnC", vec!["1".into(), "cur".into()], Some(&callee_params), &proc);
        assert_eq!(out, "otherService.fnC(1)");
    }

    #[test]
    fn test_issue136b4_cross_pkg_call_pads_only_emitted_params() {
        // Call `fnD(1)` against (p_a long, p_cur OUT refcursor, p_b Long
        // DEFAULT NULL): emitted args = p_a + p_b padding, cursor skipped.
        let proc = empty_proc();
        let mut p_b = param("p_b", "Long", Some("null"));
        p_b.sql_type = "number".into();
        let callee_params = vec![param("p_a", "long", None), out_param("p_cur", "Object", "refcursor"), p_b];
        let out = emit_cross_pkg_call("otherService", "fnD", vec!["1".into()], Some(&callee_params), &proc);
        assert_eq!(out, "otherService.fnD(1, null)");
    }

    #[test]
    fn test_issue136b4_qualified_call_narrower_than_args_is_tobefix() {
        // `other_pkg.fn_e(1,2,3)` where the only candidate takes 2 params —
        // no signature can accept 3 args; must degrade to TOBEFIX, not emit
        // a "required 2 found 3" call.
        let mut proc = empty_proc();
        proc.package = "pkg_inventory".into();
        proc.all_proc_params.insert(
            "fnE".into(),
            vec![crate::types::GlobalFnEntry {
                svc_var: "otherService".into(),
                package: "other_schema".into(),
                params: vec![param("p_a", "long", None), param("p_b", "long", None)],
                return_type: None,
                is_function: true,
                param_sig_types: vec![],
            }],
        );
        let expr = fc_expr(&["other_schema", "fn_e"], vec![int_lit(1), int_lit(2), int_lit(3)]);
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("TOBEFIX"), "got: {}", out);
        assert!(!out.contains("otherService.fnE("), "must not emit over-arity call: {}", out);
    }

    #[test]
    fn test_issue136b4_out_arg_generics_mismatch_rewraps() {
        // Caller OUT `AtomicReference<Long> pCode` into callee OUT
        // `AtomicReference<String>`: rewrap with String.valueOf(pCode.get()).
        let mut proc = empty_proc();
        proc.parameters.push(out_param("p_code", "Long", "number"));
        let callee_params = vec![out_param("p_code", "String", "varchar2")];
        let out = emit_cross_pkg_call("otherService", "fnF", vec!["pCode".into()], Some(&callee_params), &proc);
        // Issue #144 batch4c: rewrap emits explicit type arg
        // `new AtomicReference<String>(…)` (Python `_plan_out_arg` 对偶),
        // replacing the diamond form.
        assert!(
            out.contains("new java.util.concurrent.atomic.AtomicReference<String>(String.valueOf(pCode.get()))"),
            "got: {}",
            out
        );
    }

    #[test]
    fn test_issue136b4_out_arg_generics_match_passes_through() {
        // Same generic on both sides → pass the AtomicReference unchanged.
        let mut proc = empty_proc();
        proc.parameters.push(out_param("p_code", "Long", "number"));
        let callee_params = vec![out_param("p_code", "Long", "number")];
        let out = emit_cross_pkg_call("otherService", "fnF", vec!["pCode".into()], Some(&callee_params), &proc);
        assert_eq!(out, "otherService.fnF(pCode)");
    }

    #[test]
    fn test_issue136b4_replace_wraps_object_receiver() {
        // `REPLACE(v_obj, 'a', 'b')` with `Object v_obj` — Object has no
        // .replace; wrap the receiver in String.valueOf.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_obj".into(), "Object".into());
        let lit = |s: &str| ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String(s.into()));
        let expr = fc_expr(&["replace"], vec![plvar(&["v_obj"]), lit("a"), lit("b")]);
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("String.valueOf(vObj).replace(\"a\", \"b\")"), "got: {}", out);
    }

    #[test]
    fn test_issue136b4_map_list_assignment_degrades() {
        // `v_list := v_map` (Map→List) has no sound coercion → typed null +
        // TOBEFIX marker; `v_map := v_obj` (Object→Map) gets a cast.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_map".into(), "Map<String, Object>".into());
        proc.local_vars.insert("v_list".into(), "java.util.List<Object>".into());
        proc.local_vars.insert("v_obj".into(), "Object".into());
        let out = coerce_for_type("vMap", Some("java.util.List<Object>"), &proc);
        assert!(out.contains("TOBEFIX"), "got: {}", out);
        assert!(out.contains("((java.util.List<Object>) (Object) vMap)"), "got: {}", out);
        let out2 = coerce_for_type("vObj", Some("Map<String, Object>"), &proc);
        assert_eq!(out2, "((Map<String, Object>) vObj)");
        // List→Map direction: compile-safe cast through Object + marker.
        let out3 = coerce_for_type("vList", Some("Map<String, Object>"), &proc);
        assert!(out3.contains("TOBEFIX: List->Map"), "got: {}", out3);
        assert!(out3.contains("((Map<String, Object>) (Object) vList)"), "got: {}", out3);
    }

    #[test]
    fn test_issue136b4_unresolved_dotted_ref_is_tobefix() {
        // `pkg_x.node_name` where neither base nor field is declared —
        // previously emitted `pkgX.getOrDefault(...)` (undeclared identifier).
        let proc = empty_proc();
        let expr = col_expr(&["pkg_x", "node_name"]);
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("TOBEFIX: unresolved ref"), "got: {}", out);
        assert!(!out.contains("getOrDefault"), "must not emit undeclared receiver: {}", out);
    }

    #[test]
    fn test_issue136b4_subscript_on_null_receiver_is_tobefix() {
        // `null[i]` → `null.get(i)` does not compile; degrade to marker.
        let proc = empty_proc();
        let expr = ogsql_parser::ast::Expr::Subscript {
            object: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Null)),
            lower: Some(Box::new(int_lit(1))),
            upper: None,
            is_slice: false,
        };
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("TOBEFIX"), "got: {}", out);
        assert!(!out.contains("null.get("), "got: {}", out);
    }

    #[test]
    fn test_issue136b4_shared_pkg_var_dotted_ref_keeps_getordefault() {
        // issue_38 shape: `pkg_issue38_shared.global_counter` — the base is a
        // package qualifier (empty base_type) but the FIELD resolves in the
        // shared package-var registry. Must keep the legacy getOrDefault
        // form, not degrade to TOBEFIX (counter would be pinned at 1).
        let mut proc = empty_proc();
        proc.package_vars.insert(
            "global_counter".into(),
            crate::types::VarInfo {
                name: "global_counter".into(),
                java_type: "Integer".into(),
                sql_type: "INT".into(),
                default_value: Some("0".into()),
                is_constant: false,
            },
        );
        let expr = col_expr(&["pkg_issue38_shared", "global_counter"]);
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("getOrDefault(\"globalCounter\""), "got: {}", out);
        assert!(!out.contains("TOBEFIX"), "got: {}", out);
    }

    #[test]
    fn test_issue136b4_rowtype_base_dotted_ref_keeps_getordefault() {
        // A record-typed base known only via rowtype_field_types (no
        // local_vars/parameters entry) is still resolvable — keep the
        // getOrDefault form instead of TOBEFIX.
        let mut proc = empty_proc();
        proc.rowtype_field_types
            .insert("v_rec".into(), [("f_one".to_string(), "Long".to_string())].into_iter().collect());
        let expr = col_expr(&["v_rec", "f_one"]);
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("getOrDefault(\"fOne\""), "got: {}", out);
        assert!(!out.contains("TOBEFIX"), "got: {}", out);
    }

    #[test]
    fn test_issue136b5_cross_pkg_var_dotted_ref() {
        // `pkg_other.shared_flag` where pkg_other is a known package with a
        // same-named package var → `<pkg>Service.<var>` accessor, not
        // TOBEFIX / undeclared identifier.
        let mut proc = empty_proc();
        proc.cross_pkg_vars.insert(
            "pkg_other".into(),
            (
                "pkgOtherService".into(),
                [(
                    "shared_flag".to_string(),
                    crate::types::VarInfo {
                        name: "shared_flag".into(),
                        java_type: "String".into(),
                        sql_type: "VARCHAR".into(),
                        default_value: None,
                        is_constant: false,
                    },
                )]
                .into_iter()
                .collect(),
            ),
        );
        let expr = col_expr(&["pkg_other", "shared_flag"]);
        let out = expr_to_java(&expr, &proc);
        assert_eq!(out, "pkgOtherService.sharedFlag");
        // Unknown field in a known package still degrades.
        let expr2 = col_expr(&["pkg_other", "no_such_var"]);
        let out2 = expr_to_java(&expr2, &proc);
        assert!(out2.contains("TOBEFIX"), "got: {}", out2);
    }

    #[test]
    fn test_issue136b5_cross_pkg_var_write() {
        // `pkg_other.shared_flag := 'x'` — cross-package package-var WRITE
        // emits `<pkg>Service.<var> = v` (field is marked public); a write
        // to a constant var degrades to a comment instead of assigning a
        // `final` field.
        let mut proc = empty_proc();
        proc.cross_pkg_vars.insert(
            "pkg_other".into(),
            (
                "pkgOtherService".into(),
                [
                    (
                        "shared_flag".to_string(),
                        crate::types::VarInfo {
                            name: "shared_flag".into(),
                            java_type: "String".into(),
                            sql_type: "VARCHAR".into(),
                            default_value: None,
                            is_constant: false,
                        },
                    ),
                    (
                        "shared_const".to_string(),
                        crate::types::VarInfo {
                            name: "shared_const".into(),
                            java_type: "String".into(),
                            sql_type: "VARCHAR".into(),
                            default_value: None,
                            is_constant: true,
                        },
                    ),
                ]
                .into_iter()
                .collect(),
            ),
        );
        let lit = |s: &str| ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String(s.into()));
        let out = assignment_to_java(&plvar(&["pkg_other", "shared_flag"]), &lit("x"), &proc);
        assert_eq!(out, "pkgOtherService.sharedFlag = \"x\";");
        let out_const = assignment_to_java(&plvar(&["pkg_other", "shared_const"]), &lit("x"), &proc);
        assert!(out_const.starts_with("// pkg_other.shared_const"), "got: {}", out_const);
        // Unknown field keeps the legacy map-put degradation.
        let out_unknown = assignment_to_java(&plvar(&["pkg_other", "no_such"]), &lit("x"), &proc);
        assert!(
            out_unknown.contains("pkgOther") || out_unknown.contains("Map<String, Object>"),
            "got: {}",
            out_unknown
        );
    }

    #[test]
    fn test_issue136b5_cross_pkg_self_var_bare_name() {
        // Bare `pkg_other` where pkg_other is a known package AND has a
        // package var of the same name → `<pkg>Service.<var>`.
        let mut proc = empty_proc();
        proc.cross_pkg_vars.insert(
            "pkg_other".into(),
            (
                "pkgOtherService".into(),
                [(
                    "pkg_other".to_string(),
                    crate::types::VarInfo {
                        name: "pkg_other".into(),
                        java_type: "String".into(),
                        sql_type: "VARCHAR".into(),
                        default_value: None,
                        is_constant: false,
                    },
                )]
                .into_iter()
                .collect(),
            ),
        );
        let expr = col_expr(&["pkg_other"]);
        let out = expr_to_java(&expr, &proc);
        assert_eq!(out, "pkgOtherService.pkgOther");
    }

    #[test]
    fn test_issue136b5_null_receiver_string_funcs() {
        // `TRIM(NULL)`/`LENGTH(NULL)`/`LTRIM(NULL)`/`REPEAT(NULL,n)`/
        // `REVERSE(NULL)`/`ASCII(NULL)` → `null`, never `null.trim()` etc.
        let proc = empty_proc();
        let null_lit = || ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Null);
        for fname in ["trim", "length", "ltrim", "rtrim", "reverse", "ascii"] {
            let expr = fc_expr(&[fname], vec![null_lit()]);
            let out = expr_to_java(&expr, &proc);
            assert_eq!(out, "null", "{} produced: {}", fname, out);
        }
        let expr = fc_expr(&["repeat"], vec![null_lit(), int_lit(3)]);
        assert_eq!(expr_to_java(&expr, &proc), "null");
        // Non-null args unaffected.
        let lit = |s: &str| ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String(s.into()));
        let expr = fc_expr(&["trim"], vec![lit("  x  ")]);
        assert!(expr_to_java(&expr, &proc).contains(".trim()"));
    }

    #[test]
    fn test_issue136b5_replace_wraps_object_param_receiver() {
        // Object-typed IN param receiver — same String.valueOf wrap as the
        // local-var case (corpus: `Object.replace` on non-.get() receivers).
        let mut proc = empty_proc();
        proc.parameters.push(crate::types::Parameter {
            name: "p_obj".into(),
            java_type: "Object".into(),
            sql_type: "VARCHAR2".into(),
            mode: Some(crate::types::ParamMode::In),
            default_value: None,
        });
        let lit = |s: &str| ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::String(s.into()));
        let expr = fc_expr(&["replace"], vec![plvar(&["p_obj"]), lit("a"), lit("b")]);
        let out = expr_to_java(&expr, &proc);
        assert!(out.contains("String.valueOf(pObj).replace(\"a\", \"b\")"), "got: {}", out);
    }

    #[test]
    fn test_issue144_batch5f_coerce_arg_map_target_arms() {
        // batch5f/5g (Python `_coerce_java_arg` 对偶):
        // - `.get(` 实参 → Map 形参：显式 cast
        // - String 字面量/表达式 → Map<String,Object> 形参：singletonMap "_msg"
        // - 裸 Object 变量 → Map 形参：显式 cast
        let mut proc = empty_proc();
        proc.local_vars.insert("v_obj".into(), "Object".into());
        assert_eq!(
            coerce_arg_to_type("vRec.get(\"k\")", "Map<String, Object>", &proc),
            "(Map<String, Object>) vRec.get(\"k\")"
        );
        assert_eq!(
            coerce_arg_to_type("\"payload\"", "Map<String, Object>", &proc),
            "new java.util.HashMap<String, Object>(java.util.Collections.singletonMap(\"_msg\", \"payload\"))"
        );
        assert_eq!(coerce_arg_to_type("vObj", "Map<String, Object>", &proc), "(Map<String, Object>) vObj");
    }

    #[test]
    fn test_issue144_batch5g_coerce_arg_primitive_kind_boxing() {
        // batch5g (`_java_primitive_kind`/`_boxed_for` 对偶): 原始值 → 装箱
        // 类型需 Xxx.valueOf(...)（`fn(60)` int→Integer、`x.longValue()`→Long）。
        let proc = empty_proc();
        assert_eq!(coerce_arg_to_type("60", "Integer", &proc), "Integer.valueOf(60)");
        assert_eq!(coerce_arg_to_type("vX.longValue()", "Long", &proc), "Long.valueOf(vX.longValue())");
        assert_eq!(coerce_arg_to_type("true", "Boolean", &proc), "Boolean.valueOf(true)");
        // String 目标 + Map/List 源 → String.valueOf 兜底。
        let mut proc2 = empty_proc();
        proc2.local_vars.insert("v_map".into(), "Map<String, Object>".into());
        assert_eq!(coerce_arg_to_type("vMap", "String", &proc2), "String.valueOf(vMap)");
    }

    #[test]
    fn test_issue192_arith_null_guard_boxed_numeric_operands() {
        // Issue #192 round 2: boxed numeric vars may hold NULL — arithmetic
        // must PROPAGATE null (`NULL + 1` is NULL), not coerce operands to
        // zero. The whole expression is wrapped in a null-check ternary.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_count".into(), "Integer".into());
        proc.local_vars.insert("v_amt".into(), "java.math.BigDecimal".into());
        let plus = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(plvar(&["v_count"])),
            op: "+".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(1))),
        };
        let out = expr_to_java(&plus, &proc);
        assert!(out.contains("(java.util.Objects.isNull(vCount)) ? null : (vCount + 1)"), "got: {}", out);
        let mul = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(plvar(&["v_amt"])),
            op: "*".into(),
            right: Box::new(ogsql_parser::ast::Expr::Literal(ogsql_parser::ast::Literal::Integer(2))),
        };
        let out2 = expr_to_java(&mul, &proc);
        assert!(out2.contains("(java.util.Objects.isNull(vAmt)) ? null :"), "got: {}", out2);
        assert!(out2.contains(".multiply("), "got: {}", out2);
    }

    #[test]
    fn test_issue192_arith_null_propagates_through_nested_expr() {
        // `(v_a + v_b) * v_c`: the inner sum already yields NULL — the outer
        // product must guard the ternary operand too, not just bare idents.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_a".into(), "Integer".into());
        proc.local_vars.insert("v_b".into(), "Integer".into());
        proc.local_vars.insert("v_c".into(), "Integer".into());
        let inner = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(plvar(&["v_a"])),
            op: "+".into(),
            right: Box::new(plvar(&["v_b"])),
        };
        let outer = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(ogsql_parser::ast::Expr::Parenthesized(Box::new(inner))),
            op: "*".into(),
            right: Box::new(plvar(&["v_c"])),
        };
        let out = expr_to_java(&outer, &proc);
        assert!(out.contains("? null :"), "got: {}", out);
        assert!(out.contains("isNull(vC)"), "outer operand must be guarded: {}", out);
    }

    #[test]
    fn test_issue192_comparison_null_guard_three_valued_logic() {
        // `v_amt > p_amt` with nullable BigDecimal operands: SQL NULL
        // comparison is UNKNOWN — emit `(a == null || b == null) ?
        // (Boolean) null : Boolean.valueOf(cmp)` so value contexts keep
        // NULL and IF conditions fold to false.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_amt".into(), "java.math.BigDecimal".into());
        proc.parameters.push(crate::types::Parameter {
            name: "p_amt".into(),
            java_type: "java.math.BigDecimal".into(),
            sql_type: "number".into(),
            mode: None,
            default_value: None,
        });
        let gt = ogsql_parser::ast::Expr::BinaryOp {
            left: Box::new(plvar(&["v_amt"])),
            op: ">".into(),
            right: Box::new(plvar(&["p_amt"])),
        };
        let out = expr_to_java(&gt, &proc);
        assert!(
            out.contains("(java.util.Objects.isNull(vAmt) || java.util.Objects.isNull(pAmt)) ? (Boolean) null :"),
            "got: {}",
            out
        );
        assert!(out.contains(".compareTo("), "got: {}", out);
        // In condition position the NULL result must fold to false, not
        // unbox-NPE.
        let cond = bool_expr_to_java(&gt, &proc);
        assert!(cond.starts_with("Boolean.TRUE.equals("), "got: {}", cond);
    }

    #[test]
    fn test_issue192_boolean_condition_and_not_null_safe() {
        // `IF v_active THEN` / `IF NOT v_active THEN`: boxed Boolean NULL
        // must not unbox — TRUE.equals / FALSE.equals / ternary preserve
        // the UNKNOWN→false condition semantics.
        let mut proc = empty_proc();
        proc.local_vars.insert("v_active".into(), "Boolean".into());
        let var = || Box::new(plvar(&["v_active"])) as Box<ogsql_parser::ast::Expr>;
        let cond = bool_expr_to_java(var().as_ref(), &proc);
        assert_eq!(cond, "Boolean.TRUE.equals(vActive)");
        let not = ogsql_parser::ast::Expr::UnaryOp { op: "NOT".into(), expr: var() };
        let out = expr_to_java(&not, &proc);
        // `_not3` preserves NULL in value position (issue #192 round 3).
        assert_eq!(out, "_not3(vActive)");
        // The condition boundary still folds UNKNOWN→false.
        let not_cond = bool_expr_to_java(&not, &proc);
        assert_eq!(not_cond, "Boolean.TRUE.equals(_not3(vActive))");
    }
}
