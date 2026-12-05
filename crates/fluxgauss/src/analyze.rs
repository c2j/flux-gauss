use crate::context::AnalysisContext;
use crate::types::{ConversionError, PackageInfo, ProcedureInfo, UnresolvedCall};
use ogsql_parser::ast::plpgsql::PlStatement;
use std::collections::HashMap;

/// Issue #124: re-resolve parameter / package-variable Java types whose SQL
/// type names a package custom type (record → Map, collection → List<elem>).
/// `convert_params` ran during extraction before `custom_types` was fully
/// populated, so these arrive as `Object`.
fn resolve_custom_typed_symbols(proc: &mut ProcedureInfo) {
    if proc.custom_types.is_empty() {
        return;
    }
    for p in &mut proc.parameters {
        if p.java_type != "Object" {
            continue;
        }
        if let Some(ct) = crate::extract::find_custom_type(&proc.custom_types, &p.sql_type) {
            p.java_type = crate::extract::custom_type_java_type(ct);
        }
    }
    for vi in proc.package_vars.values_mut() {
        if vi.java_type != "Object" {
            continue;
        }
        if let Some(ct) = crate::extract::find_custom_type(&proc.custom_types, &vi.sql_type) {
            vi.java_type = crate::extract::custom_type_java_type(ct);
        }
    }
}

/// Review #129 B3: resolve a record field's raw SQL type text to a Java
/// type. `<table>.<col>%TYPE` anchors resolve through the DDL schema cache
/// first, then fall back to column-name inference; anything else goes
/// through the normalizing type lookup. Returns `None` when nothing
/// resolves (caller keeps the extraction-time value).
fn record_field_java_type(
    sql_type: &str,
    ddl_schema: &std::collections::HashMap<String, std::collections::HashMap<String, String>>,
) -> Option<String> {
    let lower = sql_type.to_lowercase();
    if lower.contains("%rowtype") {
        return Some("Map<String, Object>".into());
    }
    if lower.contains("%type") {
        // "[schema.]table.column%TYPE" — anchor is everything before '%'.
        let anchor = sql_type.split('%').next().unwrap_or("").trim();
        let (tbl_part, col) = anchor.rsplit_once('.')?;
        let tbl_lower = tbl_part.rsplit('.').next().unwrap_or(tbl_part).to_lowercase();
        let col_lower = col.to_lowercase();
        if let Some(cols) = ddl_schema.get(&tbl_lower) {
            if let Some(raw) = cols.get(&col_lower) {
                let normalized = crate::extract::normalize_sql_type(raw);
                if let Some(j) = crate::type_map::sql_type_to_java(&normalized) {
                    return Some(j.to_string());
                }
            }
        }
        // DDL not in sources (delivery configs may omit the table) — fall
        // back to column-name inference rather than leaving Object, so
        // generated fixtures get typed seeds instead of 145× null.
        let mut inferred = crate::type_map::infer_sql_type_from_column_name(col);
        // Review #129 §3: `*_date` columns are overwhelmingly Oracle DATE,
        // not TIMESTAMP — a Timestamp seed stringifies to
        // "yyyy-MM-dd HH:mm:ss.S" which LocalDate.parse rejects. Narrow
        // override ONLY on this record-field fallback path; the shared
        // infer_sql_type_from_column_name feeds local-var declarations
        // whose timestamp branch has a self-consistent initializer, so
        // changing it globally breaks compilation (verified rc=1).
        if inferred == "timestamp" {
            let col_l = col.to_lowercase();
            if col_l == "date" || col_l.ends_with("_date") {
                inferred = "date";
            }
        }
        return crate::type_map::sql_type_to_java(inferred).map(|s| s.to_string()).or_else(|| Some("String".into()));
    }
    crate::type_map::sql_type_to_java(sql_type).map(|s| s.to_string())
}

/// Review #129 B3: single source of truth for record field Java types.
/// Extraction collapses `<table>.<col>%TYPE` to `Object` because the DDL
/// schema cache does not exist yet; resolve it here — BEFORE the per-proc
/// `custom_types` clone — so DTO declarations, unit fixtures and
/// integration fixtures all consume the same resolved types.
pub fn resolve_custom_record_field_types(
    custom_types: &mut HashMap<String, crate::types::CustomTypeInfo>,
    ddl_schema: &std::collections::HashMap<String, std::collections::HashMap<String, String>>,
) -> Vec<(String, String, String)> {
    // Review #129 §4.4: returns (type_name, field_name, sql_type) for every
    // `%TYPE` anchor that could not be resolved at all (e.g. variable-anchored
    // `x%TYPE` with no `table.column` shape) — the caller reports these into
    // unresolved_calls instead of letting them silently stay Object/null.
    let mut unresolved = Vec::new();
    for (tname, ct) in custom_types.iter_mut() {
        if !ct.is_record {
            continue;
        }
        let sql_by_field: HashMap<&str, &str> =
            ct.field_sql_types.iter().map(|(n, t)| (n.as_str(), t.as_str())).collect();
        for (fname, jt) in ct.fields.iter_mut() {
            let Some(sql) = sql_by_field.get(fname.as_str()).copied() else { continue };
            match record_field_java_type(sql, ddl_schema) {
                Some(resolved) => *jt = resolved,
                None => {
                    if sql.to_lowercase().contains("%type") {
                        unresolved.push((tname.clone(), fname.clone(), sql.to_string()));
                    }
                }
            }
        }
    }
    unresolved
}

/// Resolve a `%ROWTYPE` table reference to { field_lower → Java type } using
/// the DDL schema cache. Shared by local-var declarations and %ROWTYPE params.
fn rowtype_fields_for_table(
    table: &str,
    ddl_schema: &std::collections::HashMap<String, std::collections::HashMap<String, String>>,
) -> HashMap<String, String> {
    let table_lower = table.split('.').next_back().unwrap_or(table).to_lowercase();
    ddl_schema
        .get(&table_lower)
        .map(|cols| {
            cols.iter()
                .map(|(col, raw_sql_type)| {
                    let sql_type = crate::extract::normalize_sql_type(raw_sql_type);
                    let java = crate::type_map::sql_type_to_java(&sql_type)
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| "String".into());
                    (col.to_lowercase(), java)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Field-type map (`field_lower → java type`) for a shim-configured composite
/// type. Extracted record fields win when the type is visible to the parser;
/// otherwise the `fields` declared in `composite_type_shims` are used (shim
/// types created via `DO $$ EXECUTE 'CREATE TYPE …'` are invisible to
/// extraction). Returns `None` when the type is not shim-configured.
fn composite_shim_fields(
    proc: &ProcedureInfo,
    sql_type: &str,
    ctx: Option<&AnalysisContext>,
) -> Option<std::collections::HashMap<String, String>> {
    let ctx = ctx?;
    if !ctx.is_composite_shim(sql_type) {
        return None;
    }
    if let Some(ct) = crate::extract::find_custom_type(&proc.custom_types, sql_type)
        .or_else(|| crate::extract::find_custom_type(&proc.custom_types, &sql_type.to_lowercase()))
    {
        if ct.is_record && !ct.fields.is_empty() {
            return Some(ct.fields.iter().map(|(n, t)| (n.to_lowercase(), t.clone())).collect());
        }
    }
    ctx.composite_shim_field_types(sql_type).cloned()
}

pub fn analyze_procedure(
    proc: &mut ProcedureInfo,
    summaries: &std::collections::HashMap<String, crate::types::PackageSummary>,
    ctx: &mut AnalysisContext,
    ddl_schema: &std::collections::HashMap<String, std::collections::HashMap<String, String>>,
    debug: bool,
) -> Result<(), ConversionError> {
    // Issue #157: analyze_procedure may run more than once per proc (AST→file
    // closure fallback re-analyzes the whole corpus) — keep the bare-RAISE
    // source count idempotent.
    proc.bare_raise_count = 0;
    proc.current_catch_var = None;
    resolve_custom_typed_symbols(proc);
    // Review #129 B3: %ROWTYPE params lower to Map<String,Object>; resolve
    // their field types from the DDL cache so generated unit/integration
    // fixtures can populate the record-shaped map instead of emitting {}.
    let rowtype_params: Vec<(String, String)> = proc
        .parameters
        .iter()
        .filter(|p| p.sql_type.to_lowercase().contains("%rowtype"))
        .map(|p| (p.name.clone(), p.sql_type.clone()))
        .collect();
    for (pname, sql_type) in rowtype_params {
        let table = sql_type.split('%').next().unwrap_or("").trim();
        let fields = rowtype_fields_for_table(table, ddl_schema);
        if !fields.is_empty() {
            proc.param_rowtype_fields.insert(pname.to_lowercase(), fields);
        }
    }
    // composite_type_shims config: params declared with a shim composite type
    // (e.g. map_object) get record field types so `p_map.k` lowers to a typed
    // List access instead of a raw Object map get.
    let shim_params: Vec<(String, String)> = proc
        .parameters
        .iter()
        .filter(|p| ctx.is_composite_shim(&p.sql_type))
        .map(|p| (p.name.clone(), p.sql_type.clone()))
        .collect();
    for (pname, sql_type) in shim_params {
        if let Some(fields) = composite_shim_fields(proc, &sql_type, Some(&*ctx)) {
            proc.param_rowtype_fields.insert(pname.to_lowercase(), fields);
        }
    }
    // Issue #144 R1-R1 (PR #145 review, gh_comment 4731279915): params declared
    // with a custom RECORD type (e.g. `p_rec IN rec_param`) also need field
    // types — they lower to Map<String,Object> but scalar field reads must
    // cast back to the declared Java type.
    let record_params: Vec<(String, String)> =
        proc.parameters.iter().map(|p| (p.name.clone(), p.sql_type.clone())).collect();
    for (pname, sql_type) in record_params {
        if proc.param_rowtype_fields.contains_key(&pname.to_lowercase()) {
            continue;
        }
        if let Some(ct) = crate::extract::find_custom_type(&proc.custom_types, &sql_type)
            .or_else(|| crate::extract::find_custom_type(&proc.custom_types, &sql_type.to_lowercase()))
        {
            if ct.is_record && !ct.fields.is_empty() {
                let fields: std::collections::HashMap<String, String> =
                    ct.fields.iter().map(|(n, t)| (n.to_lowercase(), t.clone())).collect();
                proc.param_rowtype_fields.insert(pname.to_lowercase(), fields);
            }
        }
    }
    // Issue #136 batch-4 F5: snapshot which IN params participate in NULL
    // semantics BEFORE `body` is detached for statement lowering — the
    // boxed-signature decision must be identical during expr lowering and
    // method emission.
    let null_semantic_params: Vec<String> = proc
        .parameters
        .iter()
        .filter(|p| !p.is_out() && crate::generate::service::param_in_null_semantics(proc, &p.name))
        .map(|p| p.name.to_lowercase())
        .collect();
    proc.null_semantics_params.extend(null_semantic_params);
    let body = proc.body.take();
    let mut result = Ok(());
    if let Some(ref body_inner) = body {
        fn has_goto_deep(stmts: &[PlStatement]) -> bool {
            for s in stmts {
                match s {
                    PlStatement::Goto { .. } => return true,
                    PlStatement::If(if_stmt) => {
                        if has_goto_deep(&if_stmt.node.then_stmts) {
                            return true;
                        }
                        for elsif in &if_stmt.node.elsifs {
                            if has_goto_deep(&elsif.stmts) {
                                return true;
                            }
                        }
                        if has_goto_deep(&if_stmt.node.else_stmts) {
                            return true;
                        }
                    }
                    PlStatement::Block(block) => {
                        if has_goto_deep(&block.node.body) {
                            return true;
                        }
                        if let Some(exc) = &block.node.exception_block {
                            for h in &exc.handlers {
                                if has_goto_deep(&h.statements) {
                                    return true;
                                }
                            }
                        }
                    }
                    PlStatement::Loop(loop_stmt) => {
                        if has_goto_deep(&loop_stmt.node.body) {
                            return true;
                        }
                    }
                    PlStatement::While(while_stmt) => {
                        if has_goto_deep(&while_stmt.node.body) {
                            return true;
                        }
                    }
                    PlStatement::For(for_stmt) => {
                        if has_goto_deep(&for_stmt.node.body) {
                            return true;
                        }
                    }
                    PlStatement::ForEach(for_each) => {
                        if has_goto_deep(&for_each.node.body) {
                            return true;
                        }
                    }
                    PlStatement::Case(case_stmt) => {
                        for when in &case_stmt.node.whens {
                            if has_goto_deep(&when.stmts) {
                                return true;
                            }
                        }
                        if has_goto_deep(&case_stmt.node.else_stmts) {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
            false
        }
        if has_goto_deep(&body_inner.body) {
            let analysis =
                crate::statements::goto::analyze_goto_patterns(&body_inner.body, proc, &mut ctx.source_cache);
            proc.goto_analysis = Some(analysis);
        }
        // Python first-pass 对偶：先注册全部局部 TYPE 声明再处理变量——
        // 类型声明可能排在使用它的变量之后。
        for decl in &body_inner.declarations {
            if let ogsql_parser::ast::plpgsql::PlDeclaration::Type(_) = decl {
                process_declaration(decl, proc, ddl_schema, Some(ctx));
            }
        }
        for decl in &body_inner.declarations {
            process_declaration(decl, proc, ddl_schema, Some(ctx));
        }
        let has_exceptions = body_inner.exception_block.is_some();
        if has_exceptions {
            proc.java_logic_lines.push("try {".into());
        }
        let mut stmt_ctx = crate::context::StatementContext::new(summaries);
        let pkg_key = proc.package.to_lowercase();
        if !ctx.dml_counters.contains_key(&pkg_key) {
            ctx.dml_counters.insert(pkg_key.clone(), std::collections::HashMap::new());
        }
        stmt_ctx.dml_counter = ctx.dml_counters.get(&pkg_key).cloned().unwrap_or_default();
        if !ctx.dml_used_ids.contains_key(&pkg_key) {
            ctx.dml_used_ids.insert(pkg_key.clone(), std::collections::HashSet::new());
        }
        stmt_ctx.dml_used_ids = ctx.dml_used_ids.get(&pkg_key).cloned().unwrap_or_default();
        stmt_ctx.debug = debug;
        if debug {
            stmt_ctx.stmt_lines = crate::debug::find_body_stmt_lines(proc, ctx);
        }
        for (idx, stmt) in body_inner.body.iter().enumerate() {
            stmt_ctx.current_stmt_idx = idx;
            if let Err(e) = crate::statement::process_statement(stmt, proc, &mut stmt_ctx) {
                ctx.stub_procedures.insert((proc.name.clone(), proc.parameters.len()));
                result = Err(e);
                break;
            }
        }
        // After normal processing, if GOTO pattern detected, rewrite the procedure body
        if proc.goto_analysis.as_ref().is_some_and(|a| a.pattern.is_some()) {
            let analysis = proc.goto_analysis.take().unwrap();
            proc.java_logic_lines.clear();
            proc.dml_statements.clear();
            proc.select_counter = 0;
            proc.for_loop_counter = 0;
            proc.bare_raise_count = 0;
            let rewrite_result =
                crate::statements::goto::rewrite_with_pattern(&body_inner.body, &analysis, proc, &mut stmt_ctx);
            proc.goto_analysis = Some(analysis);
            if let Err(e) = rewrite_result {
                proc.java_logic_lines.push("// TODO: GOTO pattern requires manual implementation".into());
                result = Err(e);
            } else {
                // GOTO rewrite succeeded — reset result to clear any Err from normal processing
                result = Ok(());
            }
            if has_exceptions {
                proc.java_logic_lines.insert(0, "try {".into());
            }
        }
        // Multi-WHEN EXCEPTION → chained catch on one try:
        //   try { ... } catch (A e) { ... } catch (B e) { ... }
        // Each catch line starts with "}" (closes try or previous catch).
        // Only ONE final "}" after all handlers — do NOT close per-handler
        // (that orphans subsequent catch clauses; Issue #61 / MergeSales).
        if let Some(exc_block) = &body_inner.exception_block {
            let saved_catch_var = proc.current_catch_var.take();
            for handler in &exc_block.handlers {
                let is_others = handler.conditions.is_empty()
                    || handler.conditions.iter().any(|c| c.eq_ignore_ascii_case("others"));
                let evar = format!("__e{}", {
                    let n = proc.catch_counter;
                    proc.catch_counter += 1;
                    n + 1
                });
                if is_others {
                    proc.java_logic_lines.push(format!("}} catch (Exception {evar}) {{"));
                } else {
                    let cond = handler.conditions.join(", ");
                    proc.java_logic_lines.push(format!("}} catch (BusinessException {evar}) {{ // {}", cond));
                }
                proc.java_logic_lines.push(format!("    __SQLERRM__ = {evar}.getMessage();"));
                proc.java_logic_lines.push("    __SQLCODE__ = -1;".into());
                // Issue #157: bare `RAISE;` rethrows this handler's exception.
                proc.current_catch_var = Some(evar.clone());
                for s in &handler.statements {
                    if crate::statement::process_statement(s, proc, &mut stmt_ctx).is_err() {
                        break;
                    }
                    if crate::statement::is_unreachable_after_terminal(&proc.java_logic_lines) {
                        break;
                    }
                }
                if crate::statement::is_unreachable_after_terminal(&proc.java_logic_lines) {
                    break;
                }
            }
            proc.current_catch_var = saved_catch_var;
            if has_exceptions {
                proc.java_logic_lines.push("}".into());
            }
        }
        ctx.dml_counters.insert(pkg_key.clone(), stmt_ctx.dml_counter.clone());
        ctx.dml_used_ids.insert(pkg_key, stmt_ctx.dml_used_ids.clone());
        ctx.unresolved_calls.append(&mut stmt_ctx.unresolved_calls);
    }
    // Apply any bare-local-var promotions queued by emit_cross_pkg_call (see
    // crate::expr::take_pending_out_promotions) while generating this procedure's
    // statements above — expr.rs only has `&ProcedureInfo`, so it can't write
    // proc.out_local_vars directly.
    for (var_lower, java_type) in crate::expr::take_pending_out_promotions() {
        proc.out_local_vars.insert(var_lower, java_type);
    }
    proc.body = body;
    result
}

pub fn process_declaration(
    decl: &ogsql_parser::ast::plpgsql::PlDeclaration,
    proc: &mut ProcedureInfo,
    ddl_schema: &std::collections::HashMap<String, std::collections::HashMap<String, String>>,
    mut ctx: Option<&mut AnalysisContext>,
) {
    use ogsql_parser::ast::plpgsql::PlDeclaration;
    match decl {
        PlDeclaration::Variable(var) => {
            let java_type = match &var.data_type {
                ogsql_parser::ast::plpgsql::PlDataType::PercentRowType(table) => {
                    proc.imports.insert("import java.util.Map;".into());
                    // Resolve field types from the table's DDL so field access
                    // (v_wm.wm_ts_value) can emit typed extraction.
                    let field_types = rowtype_fields_for_table(table, ddl_schema);
                    proc.rowtype_field_types.insert(var.name.to_lowercase(), field_types);
                    "Map<String, Object>".into()
                }
                ogsql_parser::ast::plpgsql::PlDataType::PercentType { table, column } => {
                    let table_lower = table.to_lowercase();
                    let column_lower = column.to_lowercase();
                    if let Some(columns) = ddl_schema.get(&table_lower) {
                        if let Some(raw_sql_type) = columns.get(&column_lower) {
                            let sql_type = crate::extract::normalize_sql_type(raw_sql_type);
                            crate::type_map::sql_type_to_java(&sql_type)
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| "String".into())
                        } else {
                            let inferred = crate::type_map::infer_sql_type_from_column_name(column);
                            crate::type_map::sql_type_to_java(inferred)
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| "String".into())
                        }
                    } else {
                        let inferred = crate::type_map::infer_sql_type_from_column_name(column);
                        crate::type_map::sql_type_to_java(inferred)
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| "String".into())
                    }
                }
                _ => {
                    let sql_type_raw = crate::extract::format_pl_data_type(&var.data_type);
                    let sql_type = crate::extract::normalize_sql_type(&sql_type_raw);
                    let sql_type_lower = sql_type.to_lowercase();
                    // Review #129 S1: resolve declared custom types BEFORE the
                    // array-name heuristic — `TYPE t_item_array IS TABLE OF
                    // r_order_item` must not be flattened to List<String> by
                    // its "_array" suffix.
                    let ct = crate::extract::find_custom_type(&proc.custom_types, &sql_type)
                        .or_else(|| crate::extract::find_custom_type(&proc.custom_types, &sql_type_lower));
                    if let Some(ct) = ct {
                        if ct.is_record {
                            proc.imports.insert("import java.util.Map;".into());
                            // composite_type_shims: record fields of a
                            // configured shim type (e.g. map_object k/v
                            // text[]) lower to typed parallel Lists.
                            if let Some(fields) = composite_shim_fields(proc, &sql_type, ctx.as_deref()) {
                                proc.rowtype_field_types.insert(var.name.to_lowercase(), fields);
                            } else if !ct.fields.is_empty() {
                                // Issue #144 R1-R1: plain custom RECORD locals
                                // (non-shim) also expose declared field types
                                // so `v.f` scalar reads cast correctly.
                                let fields: std::collections::HashMap<String, String> =
                                    ct.fields.iter().map(|(n, t)| (n.to_lowercase(), t.clone())).collect();
                                proc.rowtype_field_types.insert(var.name.to_lowercase(), fields);
                            }
                            "Map<String, Object>".into()
                        } else if let Some(ref elem) = ct.elem_java_type {
                            // Issue #124: typed collections lower to
                            // List<Elem> (record elem → List<Map<...>>).
                            proc.imports.insert("import java.util.List;".into());
                            if elem.contains("Map") {
                                proc.imports.insert("import java.util.Map;".into());
                            }
                            format!("java.util.List<{}>", elem)
                        } else {
                            proc.imports.insert("import java.util.List;".into());
                            "java.util.List<Object>".into()
                        }
                    } else {
                        // composite_type_shims: the declared type is invisible
                        // to extraction (e.g. created via DO-block EXECUTE) —
                        // field types come from the yaml declaration so
                        // `v.k`/`v.k := v.k || e` lower to typed List ops.
                        // Match on the RAW type name: `sql_type` may already
                        // be normalized to the generic "record".
                        if let Some(fields) = composite_shim_fields(proc, &sql_type_raw, ctx.as_deref()) {
                            proc.rowtype_field_types.insert(var.name.to_lowercase(), fields);
                        }
                        // Detect array-like types (e.g., pkg_param_common.arrytype, VARCHAR2_ARRAY)
                        let raw_lower = sql_type_raw.to_lowercase();
                        if raw_lower.contains("arrytype")
                            || raw_lower.contains("array_type")
                            || raw_lower.ends_with("_array")
                        {
                            proc.imports.insert("import java.util.List;".into());
                            proc.imports.insert("import java.util.Collections;".into());
                            proc.has_array_vars = true;
                            "List<String>".into()
                        } else {
                            crate::type_map::sql_type_to_java(&sql_type)
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| "Object".into())
                        }
                    }
                }
            };
            proc.local_vars.insert(var.name.to_lowercase(), java_type.clone());
            if let Some(ref mut ctx) = ctx {
                if ctx.debug {
                    if let Some(line) = crate::debug::find_var_decl_line(proc, &var.name, ctx) {
                        proc.local_var_source_lines.insert(var.name.to_lowercase(), line);
                    }
                }
            }
            if let Some(default) = &var.default {
                // Detect pkg_param_common.getarray() calls → stringToArray()
                let default_java = match default {
                    ogsql_parser::ast::Expr::FunctionCall { name, args, .. } => {
                        let name_str = name.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(".");
                        let name_lower = name_str.to_lowercase();
                        if name_lower.contains("getarray") && args.len() >= 2 {
                            let arg1 = crate::expr::expr_to_java(&args[0], proc);
                            let arg2 = crate::expr::expr_to_java(&args[1], proc);
                            proc.has_array_vars = true;
                            format!("this.stringToArray({}, {})", arg1, arg2)
                        } else {
                            crate::expr::expr_to_java(default, proc)
                        }
                    }
                    _ => crate::expr::expr_to_java(default, proc),
                };
                proc.local_var_defaults.insert(var.name.to_lowercase(), default_java);
            }
        }
        PlDeclaration::Cursor(cursor) => {
            proc.cursor_decls.insert(cursor.name.clone(), cursor.query.clone());
            if !cursor.arguments.is_empty() {
                let params: Vec<String> = cursor.arguments.iter().map(|a| a.name.clone()).collect();
                proc.cursor_params.insert(cursor.name.clone(), params);
            }
        }
        PlDeclaration::Record(rec) => {
            proc.local_vars.insert(rec.name.to_lowercase(), "Map<String, Object>".into());
            proc.imports.insert("import java.util.Map;".into());
            if let Some(ref mut ctx) = ctx {
                if ctx.debug {
                    if let Some(line) = crate::debug::find_var_decl_line(proc, &rec.name, ctx) {
                        proc.local_var_source_lines.insert(rec.name.to_lowercase(), line);
                    }
                }
            }
        }
        PlDeclaration::Type(type_decl) => {
            // Python first-pass 对偶（converter `_analyze_block` Type decl）：
            // 过程内 `TYPE t IS TABLE OF x / RECORD(...)` 注册进
            // proc.custom_types，使后续 `v t` 声明解析为 List<elem>/Map
            // 而非 Object（issue_143_records num_table 族）。
            use ogsql_parser::ast::plpgsql::PlTypeDecl;
            match type_decl {
                PlTypeDecl::TableOf { name, elem_type, .. } | PlTypeDecl::VarrayOf { name, elem_type, .. } => {
                    let elem_java = crate::extract::custom_type_elem_java(elem_type, &proc.custom_types);
                    proc.custom_types.insert(
                        name.clone(),
                        crate::types::CustomTypeInfo {
                            fields: Vec::new(),
                            field_sql_types: Vec::new(),
                            is_record: false,
                            elem_java_type: Some(elem_java),
                        },
                    );
                }
                PlTypeDecl::Record { name, fields } => {
                    let mut java_fields: Vec<(String, String)> = Vec::new();
                    let mut field_sql_types: Vec<(String, String)> = Vec::new();
                    for f in fields {
                        let sql_t = crate::extract::format_pl_data_type(&f.data_type);
                        let jt = crate::type_map::sql_type_to_java(&sql_t)
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| "Object".into());
                        java_fields.push((f.name.clone(), jt));
                        field_sql_types.push((f.name.clone(), sql_t));
                    }
                    proc.custom_types.insert(
                        name.clone(),
                        crate::types::CustomTypeInfo {
                            fields: java_fields,
                            field_sql_types,
                            is_record: true,
                            elem_java_type: None,
                        },
                    );
                }
                PlTypeDecl::RefCursor { name } => {
                    proc.custom_types.insert(
                        name.clone(),
                        crate::types::CustomTypeInfo {
                            fields: Vec::new(),
                            field_sql_types: Vec::new(),
                            is_record: false,
                            elem_java_type: None,
                        },
                    );
                }
            }
        }
        PlDeclaration::NestedProcedure(_) | PlDeclaration::NestedFunction(_) => {}
        PlDeclaration::Pragma { .. } => {}
    }
}

pub fn promote_out_local_vars(proc: &mut ProcedureInfo) {
    for param in &proc.parameters {
        if param.is_out() && !param.is_refcursor() {
            proc.imports.insert("import java.util.concurrent.atomic.AtomicReference;".into());
        }
    }
    // Local vars promoted to AtomicReference<T> for OUT-arg usage may have been
    // assigned earlier in the body (before the promoting cross-package call was
    // seen), emitting `var = expr;` against what is now an AtomicReference —
    // uncompilable. Rewrite those assignments to `var.set(expr);`.
    if proc.out_local_vars.is_empty() {
        return;
    }
    // camelCase var → carrier inner type（`AtomicReference<Long>` → `Long`）。
    let promoted: std::collections::HashMap<String, String> = proc
        .out_local_vars
        .iter()
        .map(|(k, v)| (crate::naming::snake_to_camel(k), carrier_inner(v).to_string()))
        .collect();
    if promoted.is_empty() {
        return;
    }
    // Issue #144 batch5 carrier: `.set()` 实参必须收敛到载体内层类型——
    // `vPrice.set(BigDecimal.valueOf(0))` 对 AtomicReference<Long> 不可编译。
    // RHS 先 maybe_deref_promoted（裸 promoted 引用 → .get()），再走标准
    // coerce_for_type（Python `_wrap_rhs`/`_coerce_type` 对偶）。
    static ASSIGN_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^(\s*)([A-Za-z_]\w*)\s*=\s*([^=].*);").unwrap());
    // 行内 `\bvar\b` 正则按 var 预编译一次复用（逐行 Regex::new 在
    // vars×lines 规模下会把 analyze 阶段拖入分钟级）。
    let promoted_res: Vec<(String, String, regex::Regex)> = promoted
        .iter()
        .filter_map(|(k, v)| {
            regex::Regex::new(&format!(r"\b{}\b", regex::escape(k))).ok().map(|re| (k.clone(), v.clone(), re))
        })
        .collect();
    // 先不可变地算出全部新行（coerce 需要 &proc，与字段级 mut 借用冲突）。
    let new_lines: Vec<String> = proc
        .java_logic_lines
        .iter()
        .map(|line| {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
                return line.clone();
            }
            if let Some(cap) = ASSIGN_RE.captures(line) {
                if let Some(inner) = promoted.get(&cap[2]) {
                    let expr = cap[3].to_string();
                    if !expr.trim_start().starts_with("new java.util.concurrent.atomic.AtomicReference") {
                        let coerced = coerce_carrier_rhs(&expr, inner, proc);
                        return format!("{}{}.set({});", &cap[1], &cap[2], coerced);
                    }
                }
            }
            // 复合行内赋值（select-into 产物 `{ Object _val = mapper.X(...);
            // if (_val != null) VAR = (T) _val; }`）：行首锚定的 ASSIGN_RE 漏改，
            // 会把裸值赋给 AtomicReference 变量。行内 `VAR = expr;`（非 `==`、
            // 非行首已处理形态）同样改写为 `.set(coerced)`。
            let mut out = line.clone();
            for (var_java, inner, var_re) in &promoted_res {
                out = rewrite_midline_assign(&out, var_java, inner, proc, var_re);
            }
            out
        })
        .collect();
    proc.java_logic_lines = new_lines;
    patch_promoted_var_reads(proc);
}

/// Python `_patch_promoted_var_reads` 对偶：promoted 载体变量（OUT 提升为
/// `AtomicReference<T>`）在值上下文中的裸读统一补 `.get()`，并处理
/// BigDecimal 方法链回箱、null 守卫与 String 内层数值解包。调用行
/// （`this.`/`Mapper.`/`Service.`/`svc*.`）整体跳过——其 OUT/IN 位由
/// `fix_call_arg_carriers` 位置感知改写，IN 位 `.get()` 由发射期
/// `maybe_deref_promoted` 保证。跨包 OUT 剥壳由 fix_call_arg_carriers 的
/// strip_fixes 覆盖（整参形态）。
fn patch_promoted_var_reads(proc: &mut ProcedureInfo) {
    // 载体变量清单：OUT 本地提升 + local_vars 中 AR 声明 + 本过程 OUT 参数
    // （签名即 `AtomicReference<T>`，体内裸读同样需要 `.get()`）。
    let mut vars: Vec<(String, String)> = Vec::new(); // (camel, inner)
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let push_var = |camel: String,
                    inner: String,
                    vars: &mut Vec<(String, String)>,
                    seen: &mut std::collections::HashSet<String>| {
        if !camel.is_empty() && seen.insert(camel.clone()) {
            vars.push((camel, inner));
        }
    };
    for (k, t) in &proc.out_local_vars {
        push_var(crate::naming::snake_to_camel(k), carrier_inner(t).to_string(), &mut vars, &mut seen);
    }
    for (k, t) in &proc.local_vars {
        let tt = t.trim();
        if tt.starts_with("AtomicReference<") {
            push_var(crate::naming::snake_to_camel(k), carrier_inner(tt).to_string(), &mut vars, &mut seen);
        }
    }
    for p in &proc.parameters {
        if p.is_out() {
            push_var(
                crate::naming::snake_to_camel(&p.name),
                carrier_inner(&p.java_type).to_string(),
                &mut vars,
                &mut seen,
            );
        }
    }
    if vars.is_empty() {
        return;
    }
    for (var, inner) in &vars {
        let string_inner = inner.contains("String");
        let bd_rebox = !inner.contains("BigDecimal");
        // 正则按 var 预编译一次复用——逐行 Regex::new 在 vars×lines 规模下
        // 会把 analyze 阶段拖入分钟级（issue153 实测 40min+ 未出 analyze）。
        let pats = PromotedPatterns::new(var, string_inner, bd_rebox);
        for line in proc.java_logic_lines.iter_mut() {
            *line = patch_promoted_line(line, var, string_inner, bd_rebox, &pats);
        }
    }
}

/// `patch_promoted_line` 的逐 var 预编译正则集（skip 判定 / map-get /
/// 裸读解包 / BigDecimal 回箱 / String 算术操作数）。
struct PromotedPatterns {
    skip: Vec<regex::Regex>,
    map_get: Option<regex::Regex>,
    deref: Option<regex::Regex>,
    bd_chain: Option<regex::Regex>,
    bd_paren_chain: Option<regex::Regex>,
    bd_arg: Option<regex::Regex>,
    str_arith_pre: Option<regex::Regex>,
    str_arith_post: Option<regex::Regex>,
}

impl PromotedPatterns {
    fn new(var: &str, string_inner: bool, bd_rebox: bool) -> Self {
        let skip = [
            format!(r"\b{}\s*=", regex::escape(var)),
            format!(r"\b{}\.set\s*\(", regex::escape(var)),
            format!(r"\bthis\.\w+\(.*\b{}\b", regex::escape(var)),
            format!(r"\w+Mapper\.\w+\(.*\b{}\b", regex::escape(var)),
            format!(r"\w+Service\.\w+\(.*\b{}\b", regex::escape(var)),
            format!(r"\bsvc\w*\.\w+\(.*\b{}\b", regex::escape(var)),
        ]
        .into_iter()
        .filter_map(|p| regex::Regex::new(&p).ok())
        .collect();
        let methods =
            "add|subtract|multiply|divide|setScale|negate|remainder|compareTo|abs|movePointLeft|movePointRight";
        let vget = format!("{}.get()", var);
        Self {
            skip,
            map_get: regex::Regex::new(&format!(r"(^|[^.\w]){}\.get\(([^)\s])", regex::escape(var))).ok(),
            deref: regex::Regex::new(&format!(r"\b{}\b", regex::escape(var))).ok(),
            bd_chain: bd_rebox
                .then(|| regex::Regex::new(&format!(r"\b{}\.get\(\)\s*\.({})\(", regex::escape(var), methods)).ok())
                .flatten(),
            bd_paren_chain: bd_rebox
                .then(|| {
                    regex::Regex::new(&format!(
                        r"(^|[^\w$)\].])\(\s*{}\.get\(\)\s*\)\s*\.({})\(",
                        regex::escape(var),
                        methods
                    ))
                    .ok()
                })
                .flatten(),
            bd_arg: bd_rebox
                .then(|| {
                    regex::Regex::new(&format!(
                        r"\.(add|subtract|multiply|divide|remainder|compareTo)\(\s*{}\.get\(\)\s*\)",
                        regex::escape(var)
                    ))
                    .ok()
                })
                .flatten(),
            str_arith_pre: string_inner
                .then(|| regex::Regex::new(&format!(r"(^|[^\w.)]){}\s*([*/+\-])", regex::escape(&vget))).ok())
                .flatten(),
            str_arith_post: string_inner
                .then(|| regex::Regex::new(&format!(r"([*/+\-])\s*{}", regex::escape(&vget))).ok())
                .flatten(),
        }
    }
}

fn patch_promoted_line(line: &str, var: &str, string_inner: bool, bd_rebox: bool, pats: &PromotedPatterns) -> String {
    let vget = format!("{}.get()", var);
    let mut s = line.to_string();

    // 1. Null-guard：`((Number) (var.get())).longValue()` 等数值解包在载体
    //    可能为 null 时 NPE —— 包成 `var.get() == null ? null : ...`（须在
    //    patterns_to_skip 之前，调用行内的实参也要兜底）。
    if !s.contains(&format!("({} == null ? null", vget)) {
        for accessor in ["longValue", "intValue", "doubleValue"] {
            let guarded = format!("({} == null ? null : ((Number) ({})).{}())", vget, vget, accessor);
            s = s.replace(&format!("((Number) ({})).{}()", vget, accessor), &guarded);
            s = s.replace(&format!("((Number) {}).{}()", vget, accessor), &guarded);
        }
    }

    // 2. patterns_to_skip：赋值左值 / 本变量 .set( / 含本变量的调用行。
    if pats.skip.iter().any(|re| re.is_match(&s)) {
        return s;
    }

    // 3. `var.get(key)` → `var.get().get(key)`（AR 上的 Map 式索引读）。
    if let Some(re) = &pats.map_get {
        s = re.replace_all(&s, format!("$1{}.get().get($2", var)).to_string();
    }

    // 4. 通用裸读 → `.get()`（负向 lookahead：`=`、`.set`、`.get`、`(` 结尾除外；
    //    `(?<!\.)` 用前置字符检查代替）。
    s = deref_bare_promoted(&s, var, pats.deref.as_ref());

    // 5. BigDecimal 方法链回箱：内层非 BigDecimal 时 `var.get().add(...)`
    //    / `(var.get()).add(...)` / `.add(var.get())` 实参统一经 String 回箱。
    if bd_rebox {
        if let Some(re) = &pats.bd_chain {
            s = re.replace_all(&s, format!("new java.math.BigDecimal(String.valueOf({})).${{1}}(", vget)).to_string();
        }
        // `(var.get()).method(` 形态必须是真正的括号接收者——前置字符不能是
        // 标识符/`)`/`]`/`.`。否则 `.multiply(var.get()).subtract(` 中
        // multiply 的实参括号会被误当成分组括号，把 `(` / `)` 吃掉产生
        // `.multiplynew BigDecimal(...)` 这类编译错误（issue #145 语料实测）。
        if let Some(re) = &pats.bd_paren_chain {
            s = re
                .replace_all(&s, format!("${{1}}new java.math.BigDecimal(String.valueOf({})).${{2}}(", vget))
                .to_string();
        }
        if let Some(re) = &pats.bd_arg {
            s = re.replace_all(&s, format!(".${{1}}(new java.math.BigDecimal(String.valueOf({})))", vget)).to_string();
        }
    }

    // 6. String 内层：`((Number)(var.get()))` 数值解包 → Double.parseDouble。
    if string_inner {
        s = s.replace(
            &format!("((Number) ({})).doubleValue()", vget),
            &format!("Double.parseDouble(String.valueOf({}))", vget),
        );
        s = s.replace(
            &format!("((Number) {}).doubleValue()", vget),
            &format!("Double.parseDouble(String.valueOf({}))", vget),
        );
        s = s.replace(&format!("((Number) ({}))", vget), &format!("Double.parseDouble(String.valueOf({}))", vget));
        s = s.replace(&format!("((Number) {})", vget), &format!("Double.parseDouble(String.valueOf({}))", vget));
        // 算术操作数位 `var.get() * x` / `x + var.get()`。
        let pexpr = format!("Double.parseDouble(String.valueOf({}))", vget);
        if let Some(re) = &pats.str_arith_pre {
            s = re.replace_all(&s, format!("$1{} $2", pexpr)).to_string();
        }
        if let Some(re) = &pats.str_arith_post {
            s = re.replace_all(&s, format!("$1 {}", pexpr)).to_string();
        }
    }
    s
}

/// 通用裸读改写：`\bvar\b` 后不是 `=`/`.set`/`.get`/`(` 且前字符非 `.` 时
/// 替换为 `var.get()`（Python `(?<!\.)\bvar\b(?!\s*=)(?!\s*\.set)
/// (?!\s*\.get\b)(?!\s*\()` 对偶，手工实现负向 lookaround）。
/// `_adItem`/`_adMap`/`_adCount` receiver helpers accept EITHER the map
/// itself or its `AtomicReference` carrier (they lazily seed a null
/// referent — issue #177). Unwrapping the carrier arg to `.get()` here
/// would hand the helper the null referent instead of the ref, silently
/// dropping the put / reading null. Skip a bare-var match when it is the
/// first argument of one of these helpers.
const AD_HELPER_PREFIXES: &[&str] = &["_adItem(", "_adMap(", "_adCount("];

fn is_ad_helper_receiver(s: &str, vs: usize) -> bool {
    let before = s[..vs].trim_end();
    AD_HELPER_PREFIXES.iter().any(|p| {
        if !before.ends_with(p) {
            return false;
        }
        // The helper name must not be the tail of a longer identifier
        // (`my_adItem(` must not match).
        let head = &before[..before.len() - p.len()];
        head.chars().last().is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
    })
}

fn deref_bare_promoted(s: &str, var: &str, var_re: Option<&regex::Regex>) -> String {
    let var_re = match var_re {
        Some(re) => re,
        None => return s.to_string(),
    };
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + 8);
    let mut last = 0usize;
    let mut changed = false;
    for m in var_re.find_iter(s) {
        let vs = m.start();
        let ve = m.end();
        if vs < last {
            continue;
        }
        if vs > 0 && bytes[vs - 1] == b'.' {
            continue;
        }
        if is_ad_helper_receiver(s, vs) {
            continue;
        }
        // lookahead：跳过空白，拒绝 `=`、`.set`、`.get`（词边界）、`(`。
        let mut j = ve;
        while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
            j += 1;
        }
        if j >= bytes.len() {
            continue;
        }
        let rest = &s[j..];
        if rest.starts_with('=') || rest.starts_with('(') {
            continue;
        }
        if rest.starts_with(".set") || rest.starts_with(".get") {
            // `.get` 需词边界（`.getX` 不算已解包——Python `(?!\s*\.get\b)`）。
            if rest.starts_with(".set") {
                continue;
            }
            let after = &rest[4..];
            if after.is_empty() || !(after.chars().next().unwrap().is_ascii_alphanumeric() || after.starts_with('_')) {
                continue;
            }
        }
        out.push_str(&s[last..vs]);
        out.push_str(var);
        out.push_str(".get()");
        last = ve;
        changed = true;
    }
    if !changed {
        return s.to_string();
    }
    out.push_str(&s[last..]);
    out
}

/// `.set()` RHS 收敛：裸 promoted 引用先 `.get()` 解包，再按载体内层类型
/// coerce（null/TODO-stub 原样保留，对偶 Python `_wrap_rhs` 的守卫）。
fn coerce_carrier_rhs(expr: &str, inner: &str, proc: &ProcedureInfo) -> String {
    if expr.trim() == "null" || expr.contains("TODO: implement") {
        return expr.to_string();
    }
    let deref = crate::expr::maybe_deref_promoted(expr, proc);
    crate::expr::coerce_for_type(&deref, Some(inner), proc)
}

/// 行内 `VAR = expr;` → `VAR.set(coerced);`。跳过 `==`/`=>`、`.set(`/`.get(`
/// 邻接与 `for (` 初始化位（载体变量不会作循环计数器，遇到即放弃该行）。
fn rewrite_midline_assign(
    line: &str,
    var_java: &str,
    inner: &str,
    proc: &ProcedureInfo,
    var_re: &regex::Regex,
) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len() + 8);
    let mut last = 0usize;
    let mut changed = false;
    for m in var_re.find_iter(line) {
        let vs = m.start();
        let ve = m.end();
        if vs < last {
            continue;
        }
        // 前一个字符不能是 '.'（x.VAR）或 '$'（\b 已保证右界）。
        if vs > 0 && (bytes[vs - 1] == b'.' || bytes[vs - 1] == b'$') {
            continue;
        }
        // for-init 赋值（`for (VAR = 0; ...`）不是语句赋值，跳过。
        if line[..vs].contains("for (") {
            continue;
        }
        // 跳过空白看下一个字符：必须是单个 '='（排除 '==', '=>', '>=', '<='）。
        let mut j = ve;
        while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
            j += 1;
        }
        if j >= bytes.len() || bytes[j] != b'=' || (j + 1 < bytes.len() && bytes[j + 1] == b'=') {
            continue;
        }
        // 找到语句结束的 ';'。
        let semi = match line[j..].find(';') {
            Some(off) => j + off,
            None => continue,
        };
        let expr = line[j + 1..semi].trim().to_string();
        if expr.is_empty() || expr.starts_with("new java.util.concurrent.atomic.AtomicReference") {
            continue;
        }
        out.push_str(&line[last..vs]);
        out.push_str(var_java);
        out.push_str(".set(");
        out.push_str(&coerce_carrier_rhs(&expr, inner, proc));
        out.push(')');
        last = semi;
        changed = true;
    }
    if !changed {
        return line.to_string();
    }
    out.push_str(&line[last..]);
    out
}

pub fn discover_cross_service_refs(pkg: &mut crate::types::PackageInfo, known_packages: &[String]) {
    let own_svc = format!("{}Service", {
        let cn = crate::naming::package_to_classname(&pkg.package_name);
        let mut c = cn.chars();
        match c.next() {
            Some(f) => f.to_ascii_lowercase().to_string() + c.as_str(),
            None => String::new(),
        }
    });
    let existing_calls: std::collections::HashSet<String> =
        pkg.procedures.iter().flat_map(|p| p.service_calls.iter().map(|c| c.service_name.clone())).collect();

    let system_prefixes =
        ["dbe_scheduler", "dbms_output", "dbms_random", "dbms_lob", "dbe_output", "utl_file", "dbms_sql", "dbms_job"];

    let known_svc_names: std::collections::HashMap<String, String> = known_packages
        .iter()
        .filter(|pkg_name| {
            let lower = pkg_name.to_lowercase();
            !system_prefixes.iter().any(|sp| lower.starts_with(sp))
        })
        .map(|pkg_name| {
            let cn = crate::naming::package_to_classname(pkg_name);
            let svc_name = format!("{}Service", {
                let mut c = cn.chars();
                match c.next() {
                    Some(f) => f.to_ascii_lowercase().to_string() + c.as_str(),
                    None => String::new(),
                }
            });
            (svc_name, pkg_name.clone())
        })
        .collect();

    let re = regex::Regex::new(r"(\w+Service)\.").unwrap();
    for proc in &mut pkg.procedures {
        // Declaration-section default initializers (e.g. `v NUMBER := fn_calc(...)`) are
        // rendered from `local_var_defaults` by generate/service.rs, not from
        // `java_logic_lines` (that only holds body statements). A cross-pkg call appearing
        // ONLY in a declare-section initializer would otherwise never be seen by this scan,
        // so the callee service field/constructor param/import silently never gets injected
        // (#107/#108 root cause A). Scan both sources with identical logic.
        let scan_targets: Vec<String> =
            proc.java_logic_lines.iter().cloned().chain(proc.local_var_defaults.values().cloned()).collect();
        for line in &scan_targets {
            if line.trim().starts_with("//") {
                continue;
            }
            for cap in re.captures_iter(line) {
                let svc_name = cap[1].to_string();
                if svc_name == own_svc || existing_calls.contains(&svc_name) {
                    continue;
                }
                if let Some(pkg_name) = known_svc_names.get(&svc_name) {
                    proc.service_calls.push(crate::types::ServiceCall {
                        service_name: svc_name.clone(),
                        method_name: String::new(),
                        args: Vec::new(),
                        package_name: pkg_name.clone(),
                    });
                }
            }
        }
    }
}

// Scans generated Java lines for `/* TOBEFIX: unresolved fn|name ... */` markers
// (injected by expr.rs when a bare call/identifier can't be resolved) and records
// each occurrence as an UnresolvedCall so it surfaces in the conversion report's
// existing "未解析的跨包调用" section — mirrors the discover_cross_service_refs
// post-scan pattern above (expr.rs is a pure fn with no ctx access).
pub fn collect_tobefix_warnings(pkg: &PackageInfo, ctx: &mut AnalysisContext) {
    let re = regex::Regex::new(r"TOBEFIX: unresolved (?:fn|name) ([a-zA-Z0-9_]+)\((.*?)\) - ").unwrap();
    for proc in &pkg.procedures {
        for line in &proc.java_logic_lines {
            for cap in re.captures_iter(line) {
                ctx.unresolved_calls.push(UnresolvedCall {
                    caller: format!("{}.{}", proc.package, proc.proc_name),
                    callee: cap[1].to_string(),
                    caller_file: proc.source_file.clone(),
                    args: cap[2].to_string(),
                    hint: "TOBEFIX: 函数/名称未解析（定义包不在 sources 或跨包同名冲突），需人工确认".into(),
                    caller_line: 0,
                });
            }
        }
    }
}

// ── Issue #144 batch4b: statement-level CALL OUT carrier post-pass ──
//
// Python `_fix_call_arg_carriers` 对偶。Statement CALL args are emitted while
// a promoted local's carrier inner type is still provisional — a LATER OUT
// use rewrites `out_local_vars` ("last promotion wins"), so an earlier call
// site can end up passing `AtomicReference<Old>` into an
// `AtomicReference<New>` parameter (javac: incompatible types). This pass
// runs after all statements are processed, when every carrier's FINAL inner
// type is known, and rewrites each mismatching bare-carrier OUT arg into a
// typed `_outTmpN` carrier plus a post-call writeback.

/// Split a call's argument list into top-level argument byte ranges,
/// skipping nested parens, string literals, and `//` / `/* */` comments so
/// TODO-comment commas cannot shift OUT positions (Python
/// `_call_arg_spans` 对偶).
fn call_arg_spans(args_src: &str) -> Vec<(usize, usize)> {
    let b = args_src.as_bytes();
    let mut spans = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'/' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'\'' | b'"' => {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b',' if depth == 0 => {
                spans.push((start, i));
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    if args_src.trim().is_empty() {
        return spans;
    }
    spans.push((start, b.len()));
    spans
}

fn is_bare_java_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Strip a possible `AtomicReference<...>` wrapper, returning the inner type.
fn carrier_inner(ty: &str) -> &str {
    ty.strip_prefix("AtomicReference<")
        .or_else(|| ty.strip_prefix("atomicreference<"))
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(ty)
}

pub fn fix_call_arg_carriers(proc: &mut ProcedureInfo, summaries: &HashMap<String, crate::types::PackageSummary>) {
    if proc.out_local_vars.is_empty() && !proc.parameters.iter().any(|p| p.is_out()) {
        return;
    }
    // Service-variable name → summary, mirroring the call-site derivation in
    // statement.rs (`package_to_classname` + lowercase first char + "Service").
    let mut svc_to_summary: HashMap<String, &crate::types::PackageSummary> = HashMap::new();
    for (key, summary) in summaries.iter() {
        let cn = crate::naming::package_to_classname(key);
        let mut c = cn.chars();
        let svc = match c.next() {
            Some(f) => f.to_ascii_lowercase().to_string() + c.as_str(),
            None => String::new(),
        };
        svc_to_summary.insert(format!("{}Service", svc), summary);
    }
    let self_summary = summaries
        .get(&proc.package)
        .or_else(|| {
            let lower = proc.package.to_lowercase();
            summaries.iter().find(|(k, _)| k.to_lowercase() == lower).map(|(_, v)| v)
        })
        .cloned();

    // 允许 `lhs = recv.method(args);` 赋值前缀（Python `_fix_call_arg_carriers`
    // 的 finditer 语义覆盖行内任意调用——锚定版至少覆盖赋值包装形态，
    // `return`/`if` 内嵌调用仍是已知缺口）。
    static CALL_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(\s*)(?:[A-Za-z_]\w*\s*=\s*)?(?:(this)|([A-Za-z_]\w*))\.([A-Za-z_]\w*)\((.*)\);\s*$")
            .unwrap()
    });

    let camel = crate::naming::snake_to_camel;
    // Final carrier inner per bare identifier (camelCase): promoted locals
    // from `out_local_vars`, the caller's own OUT params from `parameters`.
    let mut carrier_inners: HashMap<String, String> = HashMap::new();
    for (k, t) in &proc.out_local_vars {
        carrier_inners.insert(camel(k), carrier_inner(t).to_string());
    }
    for p in &proc.parameters {
        if p.is_out() {
            carrier_inners.insert(camel(&p.name), carrier_inner(&p.java_type).to_string());
        }
    }

    let lines = std::mem::take(&mut proc.java_logic_lines);
    let mut out_lines: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        let Some(cap) = CALL_RE.captures(&line) else {
            out_lines.push(line);
            continue;
        };
        let indent = cap[1].to_string();
        let is_this = cap.get(2).is_some();
        let recv = cap.get(3).map(|m| m.as_str()).unwrap_or("");
        let method = cap[4].to_string();
        let args_src = cap[5].to_string();
        let args_start = cap.get(5).unwrap().start();

        let summary = if is_this { self_summary.as_ref() } else { svc_to_summary.get(recv).copied() };
        let Some(summary) = summary else {
            out_lines.push(line);
            continue;
        };
        // Overload pick mirroring statement.rs: exact emitted-arity match,
        // then smallest arity >= args, else widest.
        // Emitted lines carry the Java method name (`helperNum`) while
        // `proc_name` is the SQL spelling (`helper_num`) — match via the same
        // `java_method_name` transform the call site used.
        let mut matches: Vec<&crate::types::ProcedureSummary> =
            summary.procedures.iter().filter(|p| crate::naming::java_method_name(&p.proc_name) == method).collect();
        matches.sort_by_key(|p| p.parameters.len());
        let emitted_count =
            |p: &crate::types::ProcedureSummary| p.parameters.iter().filter(|pp| !pp.dropped_from_signature()).count();
        let spans = call_arg_spans(&args_src);
        let arg_count = spans.len();
        let target = matches
            .iter()
            .find(|p| emitted_count(p) == arg_count)
            .or_else(|| matches.iter().filter(|p| emitted_count(p) >= arg_count).min_by_key(|p| emitted_count(p)))
            .or_else(|| matches.iter().max_by_key(|p| emitted_count(p)))
            .copied();
        let Some(tp) = target else {
            out_lines.push(line);
            continue;
        };
        let emitted_params: Vec<&crate::types::Parameter> =
            tp.parameters.iter().filter(|p| !p.dropped_from_signature()).collect();

        // Collect (span, arg_text, callee_inner) needing a typed temp carrier,
        // plus plain strip fixes for OUT-position `X.get()` args. Tmp names are
        // assigned at collection time so replacements can reference them.
        let mut fixes: Vec<(usize, usize, String, String, String, String)> = Vec::new();
        let mut strip_fixes: Vec<(usize, usize, String)> = Vec::new();
        for (i, &(s, e)) in spans.iter().enumerate() {
            let arg_text = args_src[s..e].trim();
            let Some(param) = emitted_params.get(i) else { continue };
            if !param.is_out() {
                continue;
            }
            // Issue #144 batch5 carrier: OUT 位实参被提前解引用成 `X.get()`
            // （target_params 解析失败时的 .get()-only 兜底）——载体本身才是
            // OUT 槽位要的形态，剥掉 `.get()` 还原传递（Python
            // `_patch_promoted_var_reads` 的 `var.get()→var` 调用行剥壳对偶）。
            if let Some(base) = arg_text.strip_suffix(".get()") {
                if is_bare_java_ident(base) && carrier_inners.contains_key(base) {
                    let seg = &args_src[s..e];
                    let lead = seg.len() - seg.trim_start().len();
                    strip_fixes.push((s + lead, s + lead + arg_text.len(), base.to_string()));
                }
                continue;
            }
            if !is_bare_java_ident(arg_text) {
                continue;
            }
            let Some(ci_inner) = carrier_inners.get(arg_text) else { continue };
            if ci_inner.is_empty() || *ci_inner == param.java_type {
                continue;
            }
            // Keep the span's surrounding whitespace; replace only the
            // trimmed identifier.
            let seg = &args_src[s..e];
            let lead = seg.len() - seg.trim_start().len();
            proc.call_out_tmp_counter += 1;
            let tmp = format!("_outTmp{}", proc.call_out_tmp_counter);
            fixes.push((
                s + lead,
                s + lead + arg_text.len(),
                tmp,
                arg_text.to_string(),
                param.java_type.clone(),
                ci_inner.clone(),
            ));
        }
        if fixes.is_empty() && strip_fixes.is_empty() {
            out_lines.push(line);
            continue;
        }

        // Rebuild the call line with `_outTmpN` placeholders.
        let mut new_args = args_src.clone();
        let mut pre_lines: Vec<String> = Vec::new();
        let mut post_lines: Vec<String> = Vec::new();
        for (_, _, tmp, arg_text, callee_inner, ci_inner) in &fixes {
            let raw_inner = format!("{}.get()", arg_text);
            let mut inner_expr = crate::expr::coerce_arg_to_type(&raw_inner, callee_inner, proc);
            // Issue #153 r6: an OUT carrier arg is null on entry — a throwing
            // numeric parse (`Long.parseLong("null")`) must degrade to null
            // instead of NFE before the callee even runs.
            if inner_expr.contains("parseLong(")
                || inner_expr.contains("parseInt(")
                || inner_expr.contains("parseDouble(")
                || inner_expr.contains("parseFloat(")
                || inner_expr.contains("new java.math.BigDecimal(")
                || inner_expr.contains("new java.math.BigInteger(")
            {
                inner_expr = format!("({} != null ? {} : null)", raw_inner, inner_expr);
            }
            pre_lines.push(format!(
                "{}java.util.concurrent.atomic.AtomicReference<{}> {} = new java.util.concurrent.atomic.AtomicReference<>({});",
                indent, callee_inner, tmp, inner_expr
            ));
            let post_inner = crate::expr::coerce_arg_to_type(&format!("{}.get()", tmp), ci_inner, proc);
            // NULL writeback fidelity: never materialize the literal "null".
            let post_expr = if post_inner.contains("String.valueOf(") {
                format!("({}.get() != null ? {} : null)", tmp, post_inner)
            } else {
                post_inner
            };
            post_lines.push(format!("{}{}.set({});", indent, arg_text, post_expr));
        }
        // Apply all arg-span replacements (temp carriers + .get() strips) in
        // descending position order so original coordinates stay valid.
        let mut replacements: Vec<(usize, usize, String)> =
            fixes.iter().map(|(s, e, tmp, _, _, _)| (*s, *e, tmp.clone())).collect();
        replacements.extend(strip_fixes.iter().cloned());
        replacements.sort_by_key(|r| std::cmp::Reverse(r.0));
        for (s, e, rep) in replacements {
            new_args.replace_range(s..e, &rep);
        }
        let mut new_line = String::with_capacity(line.len() + 16);
        new_line.push_str(&line[..args_start]);
        new_line.push_str(&new_args);
        new_line.push_str(&line[args_start + args_src.len()..]);
        for pl in pre_lines {
            out_lines.push(pl);
        }
        out_lines.push(new_line);
        for pl in post_lines {
            out_lines.push(pl);
        }
    }
    proc.java_logic_lines = out_lines;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ScanContext;

    #[test]
    fn test_analyze_context_new() {
        let ctx = AnalysisContext::new();
        assert!(ctx.package_summaries.is_empty());
        assert!(ctx.stub_procedures.is_empty());
    }

    #[test]
    fn test_scan_context_new() {
        let ctx = ScanContext::new();
        assert!(ctx.type_overrides.is_empty());
    }

    #[test]
    fn test_record_field_percent_type_resolves_via_ddl_and_inference() {
        // Review #129 B3: `<table>.<col>%TYPE` record fields must resolve to
        // concrete Java types — via DDL when present, column-name inference
        // otherwise — instead of staying Object (which produced all-null
        // fixtures and DateTimeParseException downstream).
        let mut custom_types = HashMap::new();
        custom_types.insert(
            "deposit_receipt".to_string(),
            crate::types::CustomTypeInfo {
                fields: vec![
                    ("maturity_date".to_string(), "Object".to_string()),
                    ("amount".to_string(), "Object".to_string()),
                    ("fund_code".to_string(), "Object".to_string()),
                ],
                field_sql_types: vec![
                    ("maturity_date".to_string(), "dat_trd_deposit.maturity_date%TYPE".to_string()),
                    ("amount".to_string(), "dat_trd_deposit.amount%TYPE".to_string()),
                    ("fund_code".to_string(), "dat_trd_deposit.fund_code%TYPE".to_string()),
                ],
                is_record: true,
                elem_java_type: None,
            },
        );
        // DDL present for one column only.
        let mut ddl = HashMap::new();
        let mut cols = HashMap::new();
        cols.insert("amount".to_string(), "NUMERIC(18,2)".to_string());
        ddl.insert("dat_trd_deposit".to_string(), cols);

        resolve_custom_record_field_types(&mut custom_types, &ddl);
        let ct = &custom_types["deposit_receipt"];
        let jt = |n: &str| ct.fields.iter().find(|(f, _)| f == n).map(|(_, t)| t.clone()).unwrap();
        assert_eq!(jt("amount"), "java.math.BigDecimal");
        // maturity_date: no DDL column → inference; `*_date` overrides the
        // timestamp guess to `date` (review #129 §3 — Timestamp seeds break
        // LocalDate.parse consumers).
        assert_eq!(jt("maturity_date"), "java.sql.Date");
        // fund_code: inference → varchar → String.
        assert_eq!(jt("fund_code"), "String");
    }

    #[test]
    fn test_record_field_plain_types_still_resolve() {
        // Non-%TYPE fields keep their extraction-time resolution.
        let mut custom_types = HashMap::new();
        custom_types.insert(
            "t".to_string(),
            crate::types::CustomTypeInfo {
                fields: vec![("a".to_string(), "String".to_string())],
                field_sql_types: vec![("a".to_string(), "VARCHAR2(50)".to_string())],
                is_record: true,
                elem_java_type: None,
            },
        );
        resolve_custom_record_field_types(&mut custom_types, &HashMap::new());
        assert_eq!(custom_types["t"].fields[0].1, "String");
    }

    #[test]
    fn test_out_promotion_queue_drained_after_analyze() {
        // Task 3 (#108) uses a thread_local side-channel (expr.rs's
        // PENDING_OUT_PROMOTIONS) because expr rendering only holds
        // &ProcedureInfo. analyze_procedure must drain it fully; a leftover
        // entry would leak into the NEXT procedure's promotion set. This guard
        // exists so a future parallelization (rayon etc.) fails loudly instead
        // of silently cross-contaminating procedures.
        assert!(
            crate::expr::take_pending_out_promotions().is_empty(),
            "PENDING_OUT_PROMOTIONS must be empty between procedure analyses \
             (thread_local side-channel leak)"
        );
    }

    #[test]
    fn test_patch_promoted_line_bare_var_get_reboxed_as_call_arg() {
        // issue #145 语料实测：`.multiply(var.get()).subtract(` 中 multiply 的
        // 实参括号曾被 `(var.get()).method(` 规则误吃，产出 `.multiplynew ...`。
        // 实参位应由第三条规则回箱为 `new BigDecimal(String.valueOf(var.get()))`。
        let line = r#"vYj = BD.multiply(vReturnRateOrg.get()).subtract(BD.multiply(vReturnRate.get()));"#;
        let pats = PromotedPatterns::new("vReturnRateOrg", false, true);
        let out = patch_promoted_line(line, "vReturnRateOrg", false, true, &pats);
        assert!(
            out.contains(".multiply(new java.math.BigDecimal(String.valueOf(vReturnRateOrg.get())))"),
            "got: {out}"
        );
        assert!(out.contains(".subtract("), "subtract must survive: {out}");
        assert!(!out.contains("multiplynew"), "paren-eating regression: {out}");
    }

    #[test]
    fn test_deref_bare_promoted_skips_ad_helper_receiver() {
        // Issue #177: `_adItem/__st.vMap` carriers take the AtomicReference
        // itself — appending `.get()` unwraps the referent and silently
        // drops the write / NPEs on a null seed.
        let re = regex::Regex::new(r"\bvMap\b").unwrap();
        let out = deref_bare_promoted("_adItem(vMap, _strOrNull(\"k\"), v); x = vMap.get();", "vMap", Some(&re));
        assert!(out.contains("_adItem(vMap,"), "helper arg must stay boxed: {out}");
        assert!(out.contains("x = vMap.get().get();") || out.contains("x = vMap.get()"), "got: {out}");
        // A bare promoted read elsewhere still dereferences.
        let out2 = deref_bare_promoted("foo(vMap, other);", "vMap", Some(&re));
        assert!(out2.contains("foo(vMap.get(), other);"), "got: {out2}");
        // Helper-name tail of a longer identifier must not match.
        let out3 = deref_bare_promoted("my_adItem(vMap);", "vMap", Some(&re));
        assert!(out3.contains("my_adItem(vMap.get());"), "got: {out3}");
    }

    #[test]
    fn test_patch_promoted_line_parenthesized_receiver_still_reboxes() {
        // 真正的括号接收者 `(var.get()).multiply(`（前置为运算符/起始）仍应回箱。
        let line = "x = (vReturnRateOrg.get()).multiply(y);";
        let pats = PromotedPatterns::new("vReturnRateOrg", false, true);
        let out = patch_promoted_line(line, "vReturnRateOrg", false, true, &pats);
        assert!(out.contains("new java.math.BigDecimal(String.valueOf(vReturnRateOrg.get())).multiply("), "got: {out}");
    }
}
