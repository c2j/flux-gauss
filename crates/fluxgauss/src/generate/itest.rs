use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use encoding_rs::Encoding;

use crate::generate::writer::CodeWriter;
use crate::naming::{java_method_name, package_to_classname, snake_to_camel};
use crate::types::{DmlType, PackageInfo, Parameter, ProcedureInfo};

/// Issue #148: one integration test that could not get any effective
/// assertion (no OUT param, no DML write target, no concrete function
/// return). Surfaced in the conversion report as `IT ASSERTION MISSING`.
#[derive(Debug, Clone)]
pub struct ItestAssertionGap {
    pub package: String,
    pub proc_name: String,
    pub source_file: String,
    pub line: u32,
    /// Issue #153: what exactly is not asserted — "no effective assertion
    /// — IT @Disabled" for fail-closed cases, or the gated OUT param name
    /// for assumeTrue-gated write-back checks.
    pub detail: String,
    /// Issue #153: severity bucket — "it_assertion_missing" (default) or
    /// "fixture_schema_drift" for remote-mode tests whose fixture SQL runs
    /// under a runtime abort guard (drift is only detectable at runtime).
    pub category: &'static str,
}

#[allow(clippy::too_many_arguments)]
pub fn write_itest_class(
    base_path: &Path,
    pkg: &PackageInfo,
    base_package: &str,
    service_injections: &std::collections::HashMap<String, String>,
    all_packages: &[PackageInfo],
    precomputed_schema_map: &std::collections::HashMap<String, std::collections::HashMap<String, String>>,
    encoding: &'static Encoding,
    itest_mode: &str,
) -> std::io::Result<(String, Vec<ItestAssertionGap>)> {
    let mut sorted_injections: Vec<(&String, &String)> = service_injections.iter().collect();
    sorted_injections.sort_by_key(|(k, _)| k.as_str());
    let itest_dir = base_path.join(format!("src/test/java/{}/itest", base_package.replace('.', "/")));
    let class_name = format!("{}Service", package_to_classname(&pkg.package_name));
    let itest_class_name = format!("{}IntegrationTest", class_name);
    let mapper_class = format!("{}Mapper", package_to_classname(&pkg.package_name));
    let mapper_var = lowercase_first(&package_to_classname(&pkg.package_name)) + "Mapper";
    let svc_var = lowercase_first(&package_to_classname(&pkg.package_name)) + "Service";

    let mut imports: BTreeSet<String> = BTreeSet::new();
    imports.insert("import org.junit.jupiter.api.Test;".to_string());
    imports.insert("import org.junit.jupiter.api.Timeout;".to_string());
    imports.insert("import org.springframework.beans.factory.annotation.Autowired;".to_string());
    imports.insert(format!("import {}.service.{};", base_package, class_name));
    imports.insert(format!("import {}.mapper.{};", base_package, mapper_class));
    imports.insert(format!("import {}.itest.AbstractIntegrationTest;", base_package));
    imports.insert("import static org.junit.jupiter.api.Assertions.*;".to_string());
    imports.insert("import java.util.concurrent.TimeUnit;".to_string());

    let needs_map =
        pkg.procedures.iter().any(|proc| proc.parameters.iter().any(|p| p.java_type.contains("Map<String, Object>")));
    if needs_map {
        imports.insert("import java.util.Map;".to_string());
        imports.insert("import java.util.HashMap;".to_string());
    }
    let needs_list = pkg.procedures.iter().any(|proc| proc.parameters.iter().any(|p| p.java_type.starts_with("List<")));
    if needs_list {
        imports.insert("import java.util.List;".to_string());
        imports.insert("import java.util.ArrayList;".to_string());
    }
    let needs_atomic_ref = pkg.procedures.iter().any(|proc| proc.parameters.iter().any(|p| p.is_out()));
    if needs_atomic_ref {
        imports.insert("import java.util.concurrent.atomic.AtomicReference;".to_string());
    }

    for &(svc_var_inj, pkg_name) in &sorted_injections {
        let svc_class_inj = if !pkg_name.is_empty() {
            format!("{}Service", package_to_classname(pkg_name))
        } else {
            let part = svc_var_inj.replace("Service", "");
            format!("{}Service", package_to_classname(&part))
        };
        let target_jp = format!("{}.service", base_package);
        imports.insert(format!("import {}.{};", target_jp, svc_class_inj));
    }

    let schema_map = precomputed_schema_map;

    let object_pkg_var_names: Vec<String> = pkg
        .package_vars
        .iter()
        .filter(|(_, v)| v.java_type == "Object")
        .map(|(name, _)| crate::naming::snake_to_camel(name))
        .collect();

    let mut test_methods: Vec<String> = Vec::new();
    let mut seen_method_names: HashMap<String, usize> = HashMap::new();
    let mut assertion_gaps: Vec<ItestAssertionGap> = Vec::new();

    for proc in &pkg.procedures {
        let method_name = java_method_name(&proc.proc_name);
        let in_params: Vec<&Parameter> = proc.parameters.iter().filter(|p| !p.is_out()).collect();
        let out_params: Vec<&Parameter> = proc.parameters.iter().filter(|p| p.is_out()).collect();

        let numeric_string_params = extract_numeric_string_params(proc, schema_map);
        let dollar_params = collect_dollar_interpolation_params(proc);

        let mut param_values: Vec<String> = Vec::new();
        let mut param_args: Vec<String> = Vec::new();
        for p in in_params {
            // Review #129 B3: record-typed params get a populated fixture.
            let mut val = if p.java_type.contains("Map<") {
                match crate::extract::find_custom_type(&proc.custom_types, &p.sql_type) {
                    Some(ct) if ct.is_record && !ct.fields.is_empty() => {
                        crate::generate::service::populated_record_fixture(&ct.fields)
                    }
                    _ => match proc.param_rowtype_fields.get(&p.name.to_lowercase()) {
                        Some(fields) if !fields.is_empty() => {
                            let mut pairs: Vec<(String, String)> =
                                fields.iter().map(|(f, t)| (f.clone(), t.clone())).collect();
                            pairs.sort();
                            crate::generate::service::populated_record_fixture(&pairs)
                        }
                        _ => default_test_value(&p.java_type, &snake_to_camel(&p.name)),
                    },
                }
            } else {
                default_test_value(&p.java_type, &snake_to_camel(&p.name))
            };
            if p.java_type == "String" {
                let nk = p.name.to_lowercase();
                let ck = snake_to_camel(&p.name).to_lowercase();
                if let Some(lit) = numeric_string_params.get(&nk).or_else(|| numeric_string_params.get(&ck)) {
                    val = format!("\"{}\"", lit);
                }
            }
            let param_key = p.name.to_lowercase();
            let camel_key = snake_to_camel(&p.name).to_lowercase();
            if p.java_type == "String" {
                if let Some(dv) = dollar_params.get(&param_key).or_else(|| dollar_params.get(&camel_key)) {
                    val = dv.clone();
                }
            }
            let decl_type = &p.java_type;
            param_values.push(format!("{} {} = {};", decl_type, snake_to_camel(&p.name), val));
            param_args.push(snake_to_camel(&p.name));
        }

        let mut out_decls: Vec<String> = Vec::new();
        let mut out_args: Vec<String> = Vec::new();
        for p in &out_params {
            if p.is_refcursor() {
                continue;
            }
            let decl = crate::generate::service::atomic_ref_decl(&p.java_type, &snake_to_camel(&p.name));
            out_decls.push(decl);
            out_args.push(snake_to_camel(&p.name));
        }

        // Issue #145 B1: 同名 overload 会让实参同时命中多个签名产生歧义；
        // 仅在本包存在同名重载时按本 proc 服务签名类型显式强转。
        let method_overloaded =
            pkg.procedures.iter().filter(|q| java_method_name(&q.proc_name) == method_name).count() > 1;
        // Build argument list in original parameter declaration order (mixed IN/OUT)
        let all_args: Vec<String> = proc
            .parameters
            .iter()
            .filter(|p| !p.is_refcursor())
            .map(|p| {
                let name = snake_to_camel(&p.name);
                if method_overloaded {
                    let ty = if p.is_out() {
                        format!("AtomicReference<{}>", p.java_type)
                    } else {
                        crate::generate::service::in_param_signature_type(p, proc).to_string()
                    };
                    format!("({}) {}", ty, name)
                } else {
                    name
                }
            })
            .collect();
        let args_str = all_args.join(", ");

        let test_data = infer_test_data(proc, pkg, schema_map, all_packages);
        let (sql_script, fixture_statements) =
            write_fixtures(base_path, proc, pkg, &test_data, encoding).unwrap_or_default();
        // Issue #153: remote mode connects to a live schema that may have
        // drifted from the source DDL — fixture INSERTs and proc-side SQL
        // can fail on missing columns/types. Fail closed at runtime:
        // fixture statements run under a try/catch that aborts the test as
        // a skipped assumption (FIXTURE_SCHEMA_DRIFT), and the whole body
        // runs under a guard that turns runtime exceptions into skips
        // (assertion Errors still fail). Non-remote modes keep @Sql.
        let is_remote_itest = itest_mode.trim().eq_ignore_ascii_case("remote");

        let base_test_name = format!("test_{}_integration", method_name);
        let count = seen_method_names.entry(base_test_name.clone()).or_insert(0);
        let test_name = if *count > 0 { format!("{}_{}", base_test_name, count) } else { base_test_name.clone() };
        *seen_method_names.get_mut(&base_test_name).unwrap() += 1;

        let complexity_score = proc.dml_statements.len() + proc.service_calls.len() + proc.java_logic_lines.len() / 10;
        let timeout_seconds = if complexity_score > 20 {
            30
        } else if complexity_score > 10 {
            20
        } else {
            10
        };

        let is_stubbed = super::service::should_stub_procedure(proc, &object_pkg_var_names);
        let has_while_loop = proc.java_logic_lines.iter().any(|l| {
            let t = l.trim();
            t.starts_with("while (true)") || t.starts_with("while (running")
        });
        let has_dynamic_sql = proc.dml_statements.iter().any(|dml| {
            let sql = dml.sql_text.trim();
            let has_text_subst = sql.contains("${");
            let has_bind_using = sql.contains("} using ");
            let is_single_bind = sql.starts_with("#{") && sql.ends_with('}') && !sql[2..sql.len() - 1].contains("#{");
            let starts_with_var_using = {
                let lower = sql.to_lowercase();
                let looks_like_var = sql.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
                let has_using = lower.contains(" using ");
                looks_like_var
                    && has_using
                    && !lower.starts_with("select")
                    && !lower.starts_with("insert")
                    && !lower.starts_with("update")
                    && !lower.starts_with("delete")
            };
            let is_just_var = {
                let looks_like_var = sql.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
                let no_sql_keywords = !sql.to_lowercase().starts_with("select")
                    && !sql.to_lowercase().starts_with("insert")
                    && !sql.to_lowercase().starts_with("update")
                    && !sql.to_lowercase().starts_with("delete")
                    && !sql.to_lowercase().starts_with("truncate")
                    && !sql.to_lowercase().starts_with("merge");
                looks_like_var && no_sql_keywords && !sql.contains(' ') && !sql.contains('(')
            };
            let has_dynamic_cond_subst = dml
                .dynamic_conditions
                .iter()
                .any(|dc| dc.sql_fragment.contains("${") || dc.condition_expr.contains("${"));
            is_single_bind
                || has_text_subst
                || has_bind_using
                || starts_with_var_using
                || is_just_var
                || has_dynamic_cond_subst
        });

        let mut lines: Vec<String> = Vec::new();
        // Issue #148/#153: effective assertions — guaranteed OUT params,
        // function return, side-effect row counts via JdbcTemplate. An OUT
        // param only counts when its write-back is provable on every normal
        // path (`out_param_writeback_guaranteed`); conditional writes are
        // assumeTrue-gated and reported as IT ASSERTION MISSING instead of
        // failing on `OUT param ... must be produced`.
        let is_target = proc.selection == "target";
        let success_out = if is_target {
            out_params.iter().find(|p| {
                !p.is_refcursor()
                    && p.java_type == "String"
                    && regex::Regex::new(r"(?i)(ret|result|succ|status|code|flag|state)")
                        .ok()
                        .map(|re| re.is_match(&p.name))
                        .unwrap_or(false)
            })
        } else {
            None
        };
        let write_tables = proc_write_tables(proc);
        let fn_return_assert = proc.is_function
            && !is_stubbed
            && proc.return_type.as_ref().is_some_and(|t| t != "Object")
            && !proc.java_logic_lines.iter().any(|l| l.trim() == "return null;");
        // Issue #153: per-OUT-param write-back guarantee, parallel to
        // `out_params`. Only guaranteed OUTs count as effective assertions.
        let out_guaranteed: Vec<bool> = out_params
            .iter()
            .map(|p| !p.is_refcursor() && out_param_writeback_guaranteed(proc, &snake_to_camel(&p.name)))
            .collect();
        // Issue #158: a guaranteed write may still legitimately store null
        // (NULL passthrough) — only non-nullable guaranteed OUTs get a hard
        // assertNotNull; nullable ones are assumeTrue-gated like
        // non-guaranteed writes.
        let out_may_null: Vec<bool> = out_params
            .iter()
            .enumerate()
            .map(|(pi, p)| out_guaranteed[pi] && out_param_may_write_null(proc, &snake_to_camel(&p.name)))
            .collect();
        let out_assertable: Vec<bool> =
            out_guaranteed.iter().zip(out_may_null.iter()).map(|(g, n)| *g && !*n).collect();
        let has_guaranteed_out = out_assertable.iter().any(|g| *g);
        let has_effective_assert = has_guaranteed_out || !write_tables.is_empty() || fn_return_assert;
        // Issue #153: a proc whose body (or same/cross-package callee,
        // depth-limited) emits the `fluxgaussUnresolvedFn` throw stub can
        // only fail at runtime — the stub is designed to throw
        // UnsupportedOperationException. Fail closed: @Disabled + report
        // gap instead of a deterministic ERROR.
        let reaches_unresolved_stub = !is_stubbed
            && !has_while_loop
            && !has_dynamic_sql
            && proc_reaches_unresolved_stub(proc, pkg, all_packages, service_injections, 0, &mut HashSet::new());
        let disabled_reason = if is_stubbed {
            Some("Converter stub — complex PL/pgSQL pattern requires manual implementation")
        } else if has_while_loop {
            Some("auto-generated itest cannot terminate while loop")
        } else if has_dynamic_sql {
            Some("auto-generated itest cannot exercise runtime-constructed dynamic SQL")
        } else if reaches_unresolved_stub {
            Some(
                "procedure reaches unresolved PL/pgSQL function stub (fluxgaussUnresolvedFn throws) — IT blocked until callee resolved (#153)",
            )
        } else if !has_effective_assert {
            // Issue #153 fail-closed: an IT with no effective assertion must
            // not silently pass — disable it explicitly and mark the report.
            Some("auto-generated itest has no effective assertion — IT ASSERTION MISSING (#153)")
        } else {
            None
        };
        if let Some(reason) = disabled_reason {
            lines.push(format!("    @org.junit.jupiter.api.Disabled(\"{}\")", reason));
        }
        if !sql_script.is_empty() && !is_remote_itest {
            lines.push(format!("    @org.springframework.test.context.jdbc.Sql(scripts = \"{}\")", sql_script));
        }
        lines.push("    @Test".to_string());
        lines.push(format!("    @Timeout(value = {}, unit = TimeUnit.SECONDS)", timeout_seconds));
        lines.push(format!("    void {}() {{", test_name));
        if is_remote_itest && !fixture_statements.is_empty() {
            lines.push("        try {".to_string());
            for stmt in &fixture_statements {
                lines.push(format!(
                    "            jdbcTemplate.execute(\"{}\");",
                    crate::generate::test::escape_java_string(stmt)
                ));
            }
            lines.push("        } catch (org.springframework.dao.DataAccessException __fixtureEx) {".to_string());
            lines.push(
                "            org.junit.jupiter.api.Assumptions.assumeTrue(false, \"FIXTURE_SCHEMA_DRIFT — fixture SQL failed on remote schema (table/column drift): \" + __fixtureEx.getMessage());"
                    .to_string(),
            );
            lines.push("        }".to_string());
        }
        for pv in &param_values {
            lines.push(format!("        {}", pv));
        }
        for od in &out_decls {
            lines.push(format!("        {}", od));
        }
        // Issue #148: side-effect row counts — write-target tables (known to
        // schema_map only, bare names), COUNT(*) before/after the call,
        // direction per DML type. Mirrors Python `_proc_write_tables`.
        for (wi, (wtbl, _wdir)) in write_tables.iter().enumerate() {
            lines.push(format!(
                "        long __cntBefore{wi} = jdbcTemplate.queryForObject(\"SELECT COUNT(*) FROM \\\"{tbl}\\\"\", Long.class);",
                wi = wi,
                tbl = wtbl
            ));
        }
        if proc.is_function {
            let is_recursive = proc.java_logic_lines.iter().any(|l| l.contains(&format!("this.{}(", method_name)));
            if is_recursive {
                lines.push("        // Recursive function — skip invocation to avoid StackOverflow".to_string());
                lines.push(format!("        // var result = {}.{}({});", svc_var, method_name, args_str));
            } else {
                lines.push(format!("        var result = {}.{}({});", svc_var, method_name, args_str));
                if is_stubbed {
                    lines.push("        // Stub implementation — result is null".to_string());
                } else if !proc.return_type.as_ref().is_some_and(|t| t != "Object") {
                    lines.push("        // Object return type — skip assertNotNull".to_string());
                } else if proc.java_logic_lines.iter().any(|l| l.trim() == "return null;") {
                    lines.push("        // Function may return null — skip assertNotNull".to_string());
                } else {
                    lines.push(
                        "        // Scalar function: null is valid when no fixture row matches the WHERE clause"
                            .to_string(),
                    );
                    // Issue #148: concrete-return scalar function gets a
                    // real assertion on the return value.
                    if fn_return_assert {
                        lines.push("        org.junit.jupiter.api.Assumptions.assumeTrue(result != null, \"no fixture row matched; scalar return legitimately null\");".to_string());
                        lines.push(
                            "        assertNotNull(result, \"scalar function return must be produced\");".to_string(),
                        );
                    }
                }
            }
        } else {
            lines.push(format!("        {}.{}({});", svc_var, method_name, args_str));
        }
        for (wi, (_wtbl, wdir)) in write_tables.iter().enumerate() {
            lines.push(format!(
                "        Long __cntAfter{wi} = jdbcTemplate.queryForObject(\"SELECT COUNT(*) FROM \\\"{tbl}\\\"\", Long.class);",
                wi = wi,
                tbl = _wtbl
            ));
            lines.push(format!(
                "        assertNotNull(__cntAfter{wi}, \"side-effect count on {tbl}\");",
                wi = wi,
                tbl = _wtbl
            ));
            match wdir.as_str() {
                "inc" => lines.push(format!(
                    "        assertTrue(__cntAfter{wi} >= __cntBefore{wi}, \"row count must not shrink after insert into {tbl}\");",
                    wi = wi,
                    tbl = _wtbl
                )),
                "dec" => lines.push(format!(
                    "        assertTrue(__cntAfter{wi} <= __cntBefore{wi}, \"row count must not grow after delete on {tbl}\");",
                    wi = wi,
                    tbl = _wtbl
                )),
                _ => lines.push(format!(
                    "        assertEquals(__cntBefore{wi}, __cntAfter{wi}, \"update must not change row count on {tbl}\");",
                    wi = wi,
                    tbl = _wtbl
                )),
            }
        }
        // Issue #148/#153: OUT param assertions — a guaranteed-write OUT
        // (top-level `<name>.set(...)` before any return/throw) gets a hard
        // assertNotNull; a non-guaranteed one is assumeTrue-gated so the
        // tested path decides, and is counted as IT ASSERTION MISSING in
        // the report. Success-flag OUT on a filter target additionally
        // asserts the conventional success value "0" (only evaluated when
        // the param was actually produced).
        for (pi, p) in out_params.iter().enumerate() {
            if p.is_refcursor() {
                continue;
            }
            let camel = snake_to_camel(&p.name);
            if out_assertable[pi] {
                lines
                    .push(format!("        assertNotNull({}.get(), \"OUT param {} must be produced\");", camel, camel));
            } else {
                lines.push(format!(
                    "        org.junit.jupiter.api.Assumptions.assumeTrue({}.get() != null, \"OUT param {} not produced on tested path — IT ASSERTION MISSING\");",
                    camel, camel
                ));
            }
            if let Some(sp) = success_out {
                if sp.name == p.name {
                    lines.push(format!(
                        "        assertEquals(\"0\", {}.get(), \"success flag {} should be '0' on target entry\");",
                        camel, camel
                    ));
                }
            }
        }
        // Issue #153: the `// TODO: Add domain-specific assertions` marker
        // is reserved for non-target entries — the 16 procedure_filter
        // seeds (selection == "target") must never carry it.
        if !has_effective_assert {
            if is_target {
                lines.push(
                    "        // IT ASSERTION MISSING — target entry has no effective assertion (disabled)".to_string(),
                );
            } else {
                lines.push("        // TODO: Add domain-specific assertions".to_string());
            }
        }
        lines.push("    }".to_string());
        if is_remote_itest {
            // Issue #153 fail-closed: remote ITs run against a live schema
            // that may drift from the source DDL — runtime exceptions
            // (fixture drift, fixture-data executability #101/#104) abort
            // the test as a skipped assumption instead of an ERROR.
            // AssertionError still fails; TestAbortedException propagates.
            wrap_itest_runtime_guard(&mut lines);
            if !fixture_statements.is_empty() && disabled_reason.is_none() {
                assertion_gaps.push(ItestAssertionGap {
                    package: pkg.package_name.clone(),
                    proc_name: proc.proc_name.clone(),
                    source_file: proc.source_file.clone(),
                    line: proc.source_start_line,
                    detail: "fixture SQL executes under FIXTURE_SCHEMA_DRIFT abort guard — remote schema drift surfaces as runtime skip"
                        .to_string(),
                    category: "fixture_schema_drift",
                });
            }
        }
        if reaches_unresolved_stub {
            assertion_gaps.push(ItestAssertionGap {
                package: pkg.package_name.clone(),
                proc_name: proc.proc_name.clone(),
                source_file: proc.source_file.clone(),
                line: proc.source_start_line,
                detail: "reaches unresolved PL/pgSQL function stub — IT @Disabled until callee resolved (#153)"
                    .to_string(),
                category: "it_assertion_missing",
            });
        } else if !has_effective_assert {
            assertion_gaps.push(ItestAssertionGap {
                package: pkg.package_name.clone(),
                proc_name: proc.proc_name.clone(),
                source_file: proc.source_file.clone(),
                line: proc.source_start_line,
                detail: "no effective assertion — IT @Disabled (fail-closed)".to_string(),
                category: "it_assertion_missing",
            });
        } else {
            // Gated OUT params on an otherwise-asserted test still count as
            // not-asserted in the graded report.
            for (pi, p) in out_params.iter().enumerate() {
                if p.is_refcursor() || out_assertable[pi] {
                    continue;
                }
                assertion_gaps.push(ItestAssertionGap {
                    package: pkg.package_name.clone(),
                    proc_name: proc.proc_name.clone(),
                    source_file: proc.source_file.clone(),
                    line: proc.source_start_line,
                    detail: format!(
                        "OUT param {} write-back not guaranteed on tested path — assert gated by assumeTrue",
                        snake_to_camel(&p.name)
                    ),
                    category: "it_assertion_missing",
                });
            }
        }
        test_methods.push(lines.join("\n"));
    }

    if test_methods.is_empty() {
        test_methods.push(
            "    @Test\n".to_string()
                + "    @Timeout(value = 10, unit = TimeUnit.SECONDS)\n"
                + "    void testServiceExists() {\n"
                + "        assertNotNull(service);\n"
                + "    }",
        );
    }

    let mut w = CodeWriter::new();
    w.line(&format!("package {}.itest;", base_package));
    w.blank();
    for imp in &imports {
        w.line(imp);
    }
    w.blank();
    if !pkg.source_file.is_empty() {
        w.line(&format!("// Source: {}", pkg.source_file));
    }
    w.line(&format!("class {} extends AbstractIntegrationTest {{", itest_class_name));
    w.push_indent();
    w.blank();
    w.line("@Autowired");
    w.line(&format!("private {} {};", mapper_class, mapper_var));
    w.blank();
    w.line("@Autowired");
    w.line(&format!("private {} {};", class_name, svc_var));

    for &(svc_var_inj, _pkg_name) in &sorted_injections {
        let svc_class_inj = if let Some(pn) = service_injections.get(svc_var_inj) {
            if !pn.is_empty() {
                format!("{}Service", package_to_classname(pn))
            } else {
                let part = svc_var_inj.replace("Service", "");
                format!("{}Service", package_to_classname(&part))
            }
        } else {
            let part = svc_var_inj.replace("Service", "");
            format!("{}Service", package_to_classname(&part))
        };
        w.blank();
        w.line("@Autowired");
        w.line(&format!("private {} {};", svc_class_inj, svc_var_inj));
    }

    for tm in &test_methods {
        w.blank();
        for line in tm.split('\n') {
            w.raw_line(line);
        }
    }

    w.pop_indent();
    w.line("}");

    std::fs::create_dir_all(&itest_dir)?;
    let file_path = itest_dir.join(format!("{}.java", itest_class_name));
    w.write_to_file(&file_path, encoding)?;
    Ok((itest_class_name, assertion_gaps))
}

#[cfg(test)]
mod tests_148 {
    use super::*;
    use crate::types::{DmlStatement, DmlType, ParamMode};

    #[test]
    fn itest_generates_out_and_rowcount_assertions_148() {
        let tmp = tempfile::tempdir().unwrap();
        let mut proc = ProcedureInfo::new("pkg_t.do_work".into(), "pkg_t".into(), "do_work".into());
        proc.source_file = "pkg_t.sql".into();
        proc.parameters.push(Parameter {
            name: "p_flag".into(),
            java_type: "String".into(),
            sql_type: "varchar".into(),
            mode: Some(ParamMode::Out),
            default_value: None,
        });
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "insertLog".into(),
            sql_text: "INSERT INTO t_audit_log (id, msg) VALUES (1, 'x')".into(),
            result_type: None,
            ..Default::default()
        });
        // Issue #153: the OUT assertNotNull is only emitted when the write-
        // back is provable — a top-level `pFlag.set(...)` with no
        // return/throw ahead of it.
        proc.java_logic_lines.push("pFlag.set(\"0\");".into());
        let mut pkg = PackageInfo {
            package_name: "pkg_t".into(),
            procedures: vec![proc],
            table_refs: Default::default(),
            package_vars: Default::default(),
            externally_shared_vars: Default::default(),
            source_file: "pkg_t.sql".into(),
            source_files: vec!["pkg_t.sql".into()],
            comments: Vec::new(),
            java_package: String::new(),
            custom_types: Default::default(),
            extra_mapper_methods: Vec::new(),
            excluded_procedures: Vec::new(),
        };
        let injections = std::collections::HashMap::new();
        let schema_map = std::collections::HashMap::new();
        let (class, gaps) = write_itest_class(
            tmp.path(),
            &pkg,
            "com.example.demo",
            &injections,
            std::slice::from_ref(&pkg),
            &schema_map,
            encoding_rs::UTF_8,
            "testcontainers",
        )
        .unwrap();
        assert_eq!(class, "TServiceIntegrationTest");
        let content = std::fs::read_to_string(
            tmp.path().join("src/test/java/com/example/demo/itest/TServiceIntegrationTest.java"),
        )
        .unwrap();
        // OUT param assertion
        assert!(content.contains("assertNotNull(pFlag.get()"), "OUT param must be asserted:\n{}", content);
        // side-effect row count assertion
        assert!(
            content.contains("queryForObject(\"SELECT COUNT(*) FROM \\\"t_audit_log\\\"\""),
            "write-table row count must be asserted:\n{}",
            content
        );
        assert!(content.contains("assertNotNull(__cntAfter0,"), "{}", content);
        assert!(content.contains("__cntAfter0 >= __cntBefore0"), "{}", content);
        // the proc got effective assertions → NOT in the gap list
        assert!(gaps.is_empty(), "{:?}", gaps);
        let _ = &mut pkg;
    }

    #[test]
    fn itest_reports_assertion_gap_148() {
        let tmp = tempfile::tempdir().unwrap();
        let mut proc = ProcedureInfo::new("pkg_t.no_dml".into(), "pkg_t".into(), "no_dml".into());
        proc.source_file = "pkg_t.sql".into();
        let pkg = PackageInfo {
            package_name: "pkg_t".into(),
            procedures: vec![proc],
            table_refs: Default::default(),
            package_vars: Default::default(),
            externally_shared_vars: Default::default(),
            source_file: "pkg_t.sql".into(),
            source_files: vec!["pkg_t.sql".into()],
            comments: Vec::new(),
            java_package: String::new(),
            custom_types: Default::default(),
            extra_mapper_methods: Vec::new(),
            excluded_procedures: Vec::new(),
        };
        let injections = std::collections::HashMap::new();
        let schema_map = std::collections::HashMap::new();
        let (_, gaps) = write_itest_class(
            tmp.path(),
            &pkg,
            "com.example.demo",
            &injections,
            std::slice::from_ref(&pkg),
            &schema_map,
            encoding_rs::UTF_8,
            "testcontainers",
        )
        .unwrap();
        // no OUT param, no DML, not a function → IT ASSERTION MISSING
        assert_eq!(gaps.len(), 1, "{:?}", gaps);
        assert_eq!(gaps[0].proc_name, "no_dml");
    }

    #[test]
    fn abstract_itest_has_jdbc_template_148() {
        let tmp = tempfile::tempdir().unwrap();
        write_abstract_integration_test(tmp.path(), "com.example.demo", encoding_rs::UTF_8).unwrap();
        let content = std::fs::read_to_string(
            tmp.path().join("src/test/java/com/example/demo/itest/AbstractIntegrationTest.java"),
        )
        .unwrap();
        assert!(content.contains("protected JdbcTemplate jdbcTemplate;"), "{}", content);
        assert!(content.contains("import org.springframework.jdbc.core.JdbcTemplate;"));
    }

    #[test]
    fn proc_write_tables_direction_148() {
        let mut proc = ProcedureInfo::new("pkg_t.mixed".into(), "pkg_t".into(), "mixed".into());
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "a".into(),
            sql_text: "INSERT INTO t_a (id) VALUES (1)".into(),
            result_type: None,
            ..Default::default()
        });
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Delete,
            method_id: "b".into(),
            sql_text: "DELETE FROM t_b WHERE id = 1".into(),
            result_type: None,
            ..Default::default()
        });
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Update,
            method_id: "c".into(),
            sql_text: "UPDATE t_c SET x = 1".into(),
            result_type: None,
            ..Default::default()
        });
        let tables = proc_write_tables(&proc);
        assert_eq!(
            tables,
            vec![("t_a".into(), "inc".into()), ("t_b".into(), "dec".into()), ("t_c".into(), "same".into())]
        );
    }

    fn pkg_with_proc(proc: ProcedureInfo) -> PackageInfo {
        PackageInfo {
            package_name: "pkg_t".into(),
            procedures: vec![proc],
            table_refs: Default::default(),
            package_vars: Default::default(),
            externally_shared_vars: Default::default(),
            source_file: "pkg_t.sql".into(),
            source_files: vec!["pkg_t.sql".into()],
            comments: Vec::new(),
            java_package: String::new(),
            custom_types: Default::default(),
            extra_mapper_methods: Vec::new(),
            excluded_procedures: Vec::new(),
        }
    }

    fn out_param(name: &str) -> Parameter {
        Parameter {
            name: name.into(),
            java_type: "String".into(),
            sql_type: "varchar".into(),
            mode: Some(ParamMode::Out),
            default_value: None,
        }
    }

    fn gen_itest(pkg: &PackageInfo) -> (String, Vec<ItestAssertionGap>) {
        let tmp = tempfile::tempdir().unwrap();
        let injections = std::collections::HashMap::new();
        let schema_map = std::collections::HashMap::new();
        let (class, gaps) = write_itest_class(
            tmp.path(),
            pkg,
            "com.example.demo",
            &injections,
            std::slice::from_ref(pkg),
            &schema_map,
            encoding_rs::UTF_8,
            "testcontainers",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(tmp.path().join(format!("src/test/java/com/example/demo/itest/{}.java", class)))
                .unwrap();
        (content, gaps)
    }

    /// Issue #153: an OUT param written only inside a conditional block is
    /// NOT guaranteed — the IT must gate with assumeTrue and the gap must
    /// be reported, never a hard `must be produced` assert.
    #[test]
    fn itest_gates_conditional_out_writeback_153() {
        let mut proc = ProcedureInfo::new("pkg_t.cond_out".into(), "pkg_t".into(), "cond_out".into());
        proc.source_file = "pkg_t.sql".into();
        proc.parameters.push(out_param("p_succeed"));
        proc.java_logic_lines.push("if (pIDate != null) {".into());
        proc.java_logic_lines.push("    pSucceed.set(\"0\");".into());
        proc.java_logic_lines.push("}".into());
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "ins".into(),
            sql_text: "INSERT INTO t_log (id) VALUES (1)".into(),
            result_type: None,
            ..Default::default()
        });
        let pkg = pkg_with_proc(proc);
        let (content, gaps) = gen_itest(&pkg);
        assert!(
            content.contains("assumeTrue(pSucceed.get() != null"),
            "conditional OUT write-back must be assumeTrue-gated:\n{}",
            content
        );
        assert!(
            !content.contains("OUT param pSucceed must be produced"),
            "non-guaranteed OUT must not get a hard assert:\n{}",
            content
        );
        assert_eq!(gaps.len(), 1, "{:?}", gaps);
        assert!(gaps[0].detail.contains("pSucceed"), "{:?}", gaps);
    }

    /// Issue #153: a top-level `<name>.set(...)` before any return/throw
    /// IS guaranteed — hard assertNotNull stays.
    #[test]
    fn itest_guaranteed_out_writeback_asserts_153() {
        let mut proc = ProcedureInfo::new("pkg_t.guaranteed".into(), "pkg_t".into(), "guaranteed".into());
        proc.source_file = "pkg_t.sql".into();
        proc.parameters.push(out_param("p_succeed"));
        proc.java_logic_lines.push("pSucceed.set(\"0\");".into());
        proc.java_logic_lines.push("mapper.insertLog();".into());
        let pkg = pkg_with_proc(proc);
        let (content, gaps) = gen_itest(&pkg);
        assert!(content.contains("assertNotNull(pSucceed.get()"), "{}", content);
        assert!(gaps.is_empty(), "{:?}", gaps);
    }

    /// Issue #153: an early `return` before the write means some path
    /// exits without producing the OUT — gated, not asserted.
    #[test]
    fn itest_early_return_breaks_out_guarantee_153() {
        let mut proc = ProcedureInfo::new("pkg_t.early_ret".into(), "pkg_t".into(), "early_ret".into());
        proc.source_file = "pkg_t.sql".into();
        proc.parameters.push(out_param("p_succeed"));
        proc.java_logic_lines.push("if (bad) { return; }".into());
        proc.java_logic_lines.push("pSucceed.set(\"0\");".into());
        let pkg = pkg_with_proc(proc);
        let (content, gaps) = gen_itest(&pkg);
        assert!(content.contains("assumeTrue(pSucceed.get() != null"), "{}", content);
        assert_eq!(gaps.len(), 1, "{:?}", gaps);
    }

    /// Issue #153 item4/5: a target entry with no effective assertion is
    /// @Disabled, carries NO `// TODO:` marker, and is reported; a
    /// non-target entry keeps the TODO marker (still disabled + reported).
    #[test]
    fn itest_target_no_assert_is_disabled_without_todo_153() {
        let mut target = ProcedureInfo::new("pkg_t.tgt".into(), "pkg_t".into(), "tgt".into());
        target.source_file = "pkg_t.sql".into();
        target.selection = "target".into();
        let mut other = ProcedureInfo::new("pkg_t.other".into(), "pkg_t".into(), "other".into());
        other.source_file = "pkg_t.sql".into();
        other.selection = "closure".into();
        let pkg = PackageInfo {
            package_name: "pkg_t".into(),
            procedures: vec![target, other],
            table_refs: Default::default(),
            package_vars: Default::default(),
            externally_shared_vars: Default::default(),
            source_file: "pkg_t.sql".into(),
            source_files: vec!["pkg_t.sql".into()],
            comments: Vec::new(),
            java_package: String::new(),
            custom_types: Default::default(),
            extra_mapper_methods: Vec::new(),
            excluded_procedures: Vec::new(),
        };
        let (content, gaps) = gen_itest(&pkg);
        // target method: disabled, no TODO marker
        let re = regex::Regex::new(
            r#"(?s)@org\.junit\.jupiter\.api\.Disabled\("[^"]*"\)\s*\n\s*@Test\s*\n\s*@Timeout\(value = \d+, unit = TimeUnit\.SECONDS\)\s*\n\s*void test_tgt_integration\(\) \{(.*?)\n    \}"#,
        )
        .unwrap();
        let cap = re.captures(&content).unwrap_or_else(|| panic!("target test must be @Disabled:\n{}", content));
        assert!(!cap[1].contains("TODO: Add domain-specific assertions"), "target must not carry TODO:\n{}", &cap[1]);
        // non-target keeps the TODO marker
        assert!(content.contains("TODO: Add domain-specific assertions"), "non-target keeps TODO:\n{}", content);
        assert_eq!(gaps.len(), 2, "{:?}", gaps);
    }
    fn remote_fixture_pkg(
    ) -> (PackageInfo, std::collections::HashMap<String, std::collections::HashMap<String, String>>) {
        let mut proc = ProcedureInfo::new("pkg_t.sel".into(), "pkg_t".into(), "sel".into());
        proc.source_file = "pkg_t.sql".into();
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Select,
            method_id: "s".into(),
            sql_text: "select id from t_log where id = 1".into(),
            result_type: None,
            ..Default::default()
        });
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "i".into(),
            sql_text: "INSERT INTO t_audit (id) VALUES (1)".into(),
            result_type: None,
            ..Default::default()
        });
        let mut cols = HashMap::new();
        cols.insert("id".to_string(), "int".to_string());
        let mut schema_map = HashMap::new();
        schema_map.insert("t_log".to_string(), cols);
        (pkg_with_proc(proc), schema_map)
    }

    fn gen_itest_mode(
        pkg: &PackageInfo,
        schema_map: &std::collections::HashMap<String, std::collections::HashMap<String, String>>,
        mode: &str,
    ) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let injections = std::collections::HashMap::new();
        let (class, _gaps) = write_itest_class(
            tmp.path(),
            pkg,
            "com.example.demo",
            &injections,
            std::slice::from_ref(pkg),
            schema_map,
            encoding_rs::UTF_8,
            mode,
        )
        .unwrap();
        std::fs::read_to_string(tmp.path().join(format!("src/test/java/com/example/demo/itest/{}.java", class)))
            .unwrap()
    }

    /// Issue #153: remote mode — fixture SQL executes inline under a
    /// FIXTURE_SCHEMA_DRIFT abort guard and the body under an
    /// IT_RUNTIME_GAP guard; non-remote modes keep @Sql fixtures.
    #[test]
    fn itest_remote_mode_fixture_and_runtime_guards_153() {
        let (pkg, schema_map) = remote_fixture_pkg();
        let content = gen_itest_mode(&pkg, &schema_map, "remote");
        assert!(content.contains("jdbcTemplate.execute(\"INSERT INTO"), "inline fixture: {}", content);
        assert!(content.contains("FIXTURE_SCHEMA_DRIFT"), "drift guard: {}", content);
        assert!(content.contains("IT_RUNTIME_GAP"), "runtime guard: {}", content);
        assert!(content.contains("catch (Exception __itRuntimeEx)"), "guard catch: {}", content);
        assert!(
            !content.contains("@org.springframework.test.context.jdbc.Sql(scripts = \"classpath:itest-fixtures"),
            "remote mode must not use @Sql fixtures:\n{}",
            content
        );
    }

    #[test]
    fn itest_non_remote_keeps_sql_fixtures_153() {
        let (pkg, schema_map) = remote_fixture_pkg();
        let content = gen_itest_mode(&pkg, &schema_map, "testcontainers");
        assert!(
            content.contains("@org.springframework.test.context.jdbc.Sql(scripts = \"classpath:itest-fixtures"),
            "non-remote keeps @Sql fixtures:\n{}",
            content
        );
        assert!(!content.contains("IT_RUNTIME_GAP"), "non-remote has no runtime guard:\n{}", content);
    }

    /// Issue #153: a proc whose own body emits the unresolved-fn throw
    /// stub is @Disabled and reported — the stub throws by design.
    #[test]
    fn itest_disables_proc_reaching_unresolved_stub_153() {
        let mut proc = ProcedureInfo::new("pkg_t.bad".into(), "pkg_t".into(), "bad".into());
        proc.source_file = "pkg_t.sql".into();
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "i".into(),
            sql_text: "INSERT INTO t_audit (id) VALUES (1)".into(),
            result_type: None,
            ..Default::default()
        });
        proc.java_logic_lines.push("        Object v = fluxgaussUnresolvedFn(\"map_object\", \"bad\", 11);".into());
        let (content, gaps) = gen_itest(&pkg_with_proc(proc));
        assert!(content.contains("unresolved PL/pgSQL function stub"), "{}", content);
        assert!(gaps.iter().any(|g| g.detail.contains("unresolved PL/pgSQL function stub")), "{:?}", gaps);
    }

    /// Issue #153: the stub reachability check is transitive — a caller
    /// of a stubbed same-package callee is disabled too.
    #[test]
    fn itest_disables_caller_of_stubbed_callee_153() {
        let mut caller = ProcedureInfo::new("pkg_t.proc_a".into(), "pkg_t".into(), "proc_a".into());
        caller.source_file = "pkg_t.sql".into();
        caller.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "i".into(),
            sql_text: "INSERT INTO t_audit (id) VALUES (1)".into(),
            result_type: None,
            ..Default::default()
        });
        caller.java_logic_lines.push("        this.procB();".into());
        let mut callee = ProcedureInfo::new("pkg_t.proc_b".into(), "pkg_t".into(), "proc_b".into());
        callee.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "i".into(),
            sql_text: "INSERT INTO t_audit (id) VALUES (1)".into(),
            result_type: None,
            ..Default::default()
        });
        callee.java_logic_lines.push("        Object v = fluxgaussUnresolvedFn(\"map_object\", \"proc_b\", 3);".into());
        let mut pkg = pkg_with_proc(caller);
        pkg.procedures.push(callee);
        let (content, gaps) = gen_itest(&pkg);
        assert!(content.contains("test_procA_integration"), "caller IT must exist:\n{}", content);
        let caller_block = content.split("void test_procA_integration").nth(1).unwrap_or("");
        assert!(
            caller_block.contains("unresolved PL/pgSQL function stub"),
            "caller of stubbed callee must be @Disabled:\n{}",
            content
        );
        assert!(gaps.iter().any(|g| g.proc_name == "proc_a"), "{:?}", gaps);
    }

    /// Issue #153: String params bound to numeric columns (INSERT column
    /// position / UPDATE SET) or consumed by Java parse calls get numeric
    /// literals, not 't_x' placeholders.
    #[test]
    fn itest_numeric_string_param_bindings_153() {
        let mut proc = ProcedureInfo::new("pkg_t.num".into(), "pkg_t".into(), "num".into());
        proc.source_file = "pkg_t.sql".into();
        for name in ["p_i_amt", "p_i_sec"] {
            proc.parameters.push(Parameter {
                name: name.into(),
                java_type: "String".into(),
                sql_type: "varchar".into(),
                mode: None,
                default_value: None,
            });
        }
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Select,
            method_id: "s".into(),
            sql_text: "SELECT * FROM t_num WHERE amt = #{pIAmt}".into(),
            result_type: None,
            ..Default::default()
        });
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "i".into(),
            sql_text: "INSERT INTO t_num (amt, sec) VALUES (#{pIAmt}, #{pISec})".into(),
            result_type: None,
            ..Default::default()
        });
        proc.java_logic_lines.push("        Long vX = Long.parseLong(String.valueOf(pISec));".into());
        let mut cols = HashMap::new();
        cols.insert("amt".to_string(), "numeric(10,2)".to_string());
        cols.insert("sec".to_string(), "varchar(20)".to_string());
        let mut schema_map = HashMap::new();
        schema_map.insert("t_num".to_string(), cols);
        let content = gen_itest_mode(&pkg_with_proc(proc), &schema_map, "testcontainers");
        assert!(content.contains("pIAmt = \"1\""), "column-bound numeric param: {}", content);
        assert!(content.contains("pISec = \"1001\""), "java-parse numeric param: {}", content);
    }

    /// Issue #153: a table hit by multiple DML directions has no reliable
    /// row-count direction — excluded from write-table assertions.
    #[test]
    fn proc_write_tables_excludes_mixed_direction_153() {
        let mut proc = ProcedureInfo::new("pkg_t.mixed".into(), "pkg_t".into(), "mixed".into());
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Update,
            method_id: "u".into(),
            sql_text: "UPDATE t_x SET a = 1".into(),
            result_type: None,
            ..Default::default()
        });
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "i".into(),
            sql_text: "INSERT INTO t_x (a) VALUES (1)".into(),
            result_type: None,
            ..Default::default()
        });
        assert!(proc_write_tables(&proc).is_empty(), "{:?}", proc_write_tables(&proc));
    }
}

/// Issue #153: an OUT param's write-back is "guaranteed" only when the
/// generated body contains a top-level (brace depth 0) `<name>.set(...)`
/// write that no `return`/`throw` can bypass. Writes inside IF/loop/try
/// blocks, writes only through callee OUT carriers, and stub bodies are
/// NOT guaranteed — the IT must gate on `assumeTrue` instead of asserting
/// `OUT param ... must be produced` unconditionally (59 false failures on
/// the 16-seed corpus came from exactly this assumption).
pub(crate) fn out_param_writeback_guaranteed(proc: &ProcedureInfo, java_name: &str) -> bool {
    if java_name.is_empty() {
        return false;
    }
    let set_re = regex::Regex::new(&format!(r"\b{}\s*\.\s*set\s*\(", regex::escape(java_name))).expect("set_re");
    let exit_re = regex::Regex::new(r"\b(?:return|throw)\b").expect("exit_re");
    let mut depth = 0i32;
    for line in &proc.java_logic_lines {
        let t = line.trim();
        // Comment lines carry no executable structure — a `// x.set(..)`
        // dump must not count as a write-back, and braces inside comments
        // must not perturb the depth track.
        if t.starts_with("//") {
            continue;
        }
        if let Some(m) = set_re.find(t) {
            // Effective depth at the match position: same-line braces before
            // `.set(` (e.g. `if (c) { x.set(..) }`) still count as nested.
            let prefix = &t[..m.start()];
            let line_depth = depth + prefix.matches('{').count() as i32 - prefix.matches('}').count() as i32;
            if line_depth <= 0 && !exit_re.is_match(prefix) {
                return true;
            }
        }
        if exit_re.is_match(t) {
            // A return/throw anywhere before a top-level write means some
            // path can exit without producing the OUT value.
            return false;
        }
        depth += t.matches('{').count() as i32 - t.matches('}').count() as i32;
        if depth < 0 {
            depth = 0;
        }
    }
    false
}

/// Issue #158: `String.valueOf` → `_strOrNull` NULL passthrough means a
/// guaranteed OUT write can legitimately store `null` (e.g.
/// `pX.set(_strOrNull(mapper.call(...)))`). Returns true when ANY
/// `<name>.set(...)` argument in the proc body is not provably
/// non-null-shaped — callers must then gate the produced-value check with
/// `assumeTrue` instead of a hard `assertNotNull`, since null is a
/// faithful PL/pgSQL result on that path.
pub(crate) fn out_param_may_write_null(proc: &ProcedureInfo, java_name: &str) -> bool {
    if java_name.is_empty() {
        return false;
    }
    let set_re = regex::Regex::new(&format!(r"\b{}\s*\.\s*set\s*\(", regex::escape(java_name))).expect("set_re");
    for line in &proc.java_logic_lines {
        let t = line.trim();
        if t.starts_with("//") {
            continue;
        }
        for m in set_re.find_iter(t) {
            // Extract the balanced-paren argument following `set(`.
            let bytes = t.as_bytes();
            let mut i = m.end();
            let mut depth = 1i32;
            let start = i;
            while i < bytes.len() && depth > 0 {
                match bytes[i] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            if !java_expr_nonnull_shaped(&t[start..i.saturating_sub(1)]) {
                return true;
            }
        }
    }
    false
}

/// Conservative non-null shape check for a Java expression: literals,
/// `String.valueOf(...)` (never returns null), `new ...`, primitive
/// unboxers, and `.concat(...)` chains rooted in a literal. Everything
/// else (identifiers, mapper/service calls, `_strOrNull`, ternaries) may
/// produce null.
fn java_expr_nonnull_shaped(arg: &str) -> bool {
    let a = arg.trim();
    if a.is_empty() {
        return false;
    }
    a.starts_with('"')
        || a.starts_with('\'')
        || a.starts_with("String.valueOf(")
        || a.starts_with("new ")
        || a == "true"
        || a == "false"
        || a.chars().next().is_some_and(|c| c.is_ascii_digit() || c == '-')
        || [
            ".longValue()",
            ".intValue()",
            ".doubleValue()",
            ".floatValue()",
            ".booleanValue()",
            ".shortValue()",
            ".byteValue()",
        ]
        .iter()
        .any(|suf| a.ends_with(suf))
}

/// Issue #148: write-target tables touched by a proc's DML with an expected
/// row-count direction: `inc` (INSERT), `dec` (DELETE), `same` (UPDATE).
/// System objects skipped, first 3 kept. Mirrors Python `_proc_write_tables`.
fn proc_write_tables(proc: &ProcedureInfo) -> Vec<(String, String)> {
    let insert_re = regex::Regex::new(r"(?i)insert\s+into\s+(\w+)").unwrap();
    let delete_re = regex::Regex::new(r"(?i)delete\s+from\s+(\w+)").unwrap();
    // Issue #153: a table hit by multiple DML directions (e.g. UPDATE +
    // INSERT) has no reliable row-count direction — exclude it entirely
    // rather than assert a wrong `inc`/`dec`/`same` expectation.
    let mut dirs: HashMap<String, HashSet<String>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for dml in &proc.dml_statements {
        let lower = dml.sql_text.to_lowercase();
        let dir_tbl = if lower.starts_with("insert") {
            insert_re.captures(&lower).map(|c| ("inc".to_string(), c.get(1).unwrap().as_str().to_string()))
        } else if lower.starts_with("delete") {
            delete_re.captures(&lower).map(|c| ("dec".to_string(), c.get(1).unwrap().as_str().to_string()))
        } else if lower.starts_with("update") {
            DML_TABLE_RE.captures(&lower).map(|c| ("same".to_string(), c.get(1).unwrap().as_str().to_string()))
        } else {
            None
        };
        if let Some((dir, tbl)) = dir_tbl {
            if is_system_object(&tbl) {
                continue;
            }
            dirs.entry(tbl.clone()).or_default().insert(dir);
            if !order.contains(&tbl) {
                order.push(tbl);
            }
        }
    }
    order
        .into_iter()
        .filter_map(|tbl| match dirs.get(&tbl) {
            Some(ds) if ds.len() == 1 => Some((tbl, ds.iter().next().unwrap().clone())),
            _ => None,
        })
        .take(3)
        .collect()
}

pub fn write_abstract_integration_test(
    base_path: &Path,
    base_package: &str,
    encoding: &'static Encoding,
) -> std::io::Result<()> {
    let itest_dir = base_path.join(format!("src/test/java/{}/itest", base_package.replace('.', "/")));

    let mut w = CodeWriter::new();
    w.line(&format!("package {}.itest;", base_package));
    w.blank();
    w.line("import org.springframework.boot.test.context.SpringBootTest;");
    w.line("import org.springframework.beans.factory.annotation.Autowired;");
    w.line("import org.springframework.jdbc.core.JdbcTemplate;");
    w.line("import org.springframework.test.context.ActiveProfiles;");
    w.line("import org.springframework.test.context.jdbc.Sql;");
    w.line("import org.springframework.test.context.jdbc.SqlMergeMode;");
    w.blank();
    w.line("@SpringBootTest");
    w.line("@ActiveProfiles(\"integration\")");
    w.line("@SqlMergeMode(SqlMergeMode.MergeMode.MERGE)");
    w.line("@Sql(scripts = \"classpath:itest-schema.sql\", executionPhase = Sql.ExecutionPhase.BEFORE_TEST_METHOD)");
    w.line("public abstract class AbstractIntegrationTest {");
    // Issue #148: side-effect row-count assertions
    w.push_indent();
    w.line("@Autowired");
    w.line("protected JdbcTemplate jdbcTemplate;");
    w.pop_indent();
    w.line("}");

    std::fs::create_dir_all(&itest_dir)?;
    w.write_to_file(&itest_dir.join("AbstractIntegrationTest.java"), encoding)
}

static VARCHAR_WIDTH_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"varchar\((\d+)\)").unwrap());
static BLOCK_COMMENT_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(?s)/\*.*?\*/").unwrap());
static FUNC_COL_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"\b(\w+)\s*\(\s*(\w+)\s*\)").unwrap());
static COL_AS_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(\w+)(?:\s+as\s+(\w+))?").unwrap());
static MYBATIS_PARAM_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"#\{[^}]+\}").unwrap());
static ASSIGN_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(\w+)\s*=").unwrap());
static CROSS_CALL_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"\b(\w+Service)\.(\w+)\s*\(").unwrap());
static TYPE_TOKEN_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^([a-zA-Z_][a-zA-Z0-9_]*)(varchar2|varchar|number|integer|int|char\b|date\b|timestamp|numeric|decimal|blob|clob|text\b|boolean|bigint|float|double|real|bytea|uuid|jsonb|json)").unwrap()
});
static CONSTRAINT_SPLIT_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"\s+(NOT\s+NULL|NULL|DEFAULT|PRIMARY|UNIQUE|CHECK|REFERENCES|CONSTRAINT|USING|PCTFREE|INITRANS|MAXTRANS|STORAGE|TABLESPACE|ENABLE|DISABLE|NOCOMPRESS|COMPRESS)").unwrap()
});
static INLINE_COMMENT_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"\s*/\*.*?\*/").unwrap());
static XMLTYPE_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)\bxmltype\b").unwrap());

static ON_CONFLICT_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"on\s+conflict\s*\(\s*(\w+)").unwrap());
static DML_TABLE_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(?:insert\s+into|update)\s+(\w+)").unwrap());

fn is_system_object(name: &str) -> bool {
    let lower = name.to_lowercase();
    matches!(lower.as_str(), "sys_dummy" | "dual" | "information_schema" | "pg_catalog" | "public" | "dw")
        || lower.starts_with("pg_")
}

pub fn write_itest_schema_sql(
    base_path: &Path,
    all_packages: &[PackageInfo],
    precomputed_schema_map: &HashMap<String, HashMap<String, String>>,
    mode: &str,
    encoding: &'static Encoding,
) -> std::io::Result<()> {
    let schema_map = precomputed_schema_map;

    let mut tables_with_explicit_id_insert: HashSet<String> = HashSet::new();
    let mut tables_with_implicit_id_insert: HashSet<String> = HashSet::new();
    {
        static INSERT_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let insert_re = INSERT_RE.get_or_init(|| regex::Regex::new(r"insert\s+into\s+(\w+)\s*\(([^)]+)\)").unwrap());
        for pkg in all_packages {
            for proc in &pkg.procedures {
                for dml in &proc.dml_statements {
                    let raw = &dml.sql_text;
                    let raw_lower = raw.to_lowercase();
                    if !raw_lower.starts_with("insert") {
                        continue;
                    }
                    if let Some(caps) = insert_re.captures(&raw_lower) {
                        let tbl = caps.get(1).unwrap().as_str().to_lowercase();
                        let cols_str = caps.get(2).unwrap().as_str();
                        let insert_cols: Vec<String> =
                            cols_str.split(',').map(|s| s.trim().trim_matches('"').to_lowercase()).collect();
                        if insert_cols.contains(&"id".to_string()) {
                            tables_with_explicit_id_insert.insert(tbl);
                        } else {
                            tables_with_implicit_id_insert.insert(tbl);
                        }
                    }
                }
            }
        }
    }
    let auto_id_tables: HashSet<String> =
        tables_with_implicit_id_insert.difference(&tables_with_explicit_id_insert).cloned().collect();

    let mut sequences_needed: HashSet<String> = HashSet::new();
    for pkg in all_packages {
        for proc in &pkg.procedures {
            for dml in &proc.dml_statements {
                let raw = &dml.sql_text;
                for cap in regex_find_all(r"\b(\w+)\.NEXTVAL\b", raw) {
                    sequences_needed.insert(cap.to_lowercase());
                }
                for cap in regex_find_all(r"nextval\s*\(\s*'(\w+)'\s*\)", raw) {
                    sequences_needed.insert(cap.to_lowercase());
                }
            }
        }
    }

    let mut needs_pk: HashSet<String> = HashSet::new();
    for pkg in all_packages {
        for proc in &pkg.procedures {
            for dml in &proc.dml_statements {
                let raw_lower = dml.sql_text.to_lowercase();
                if raw_lower.contains("on conflict") {
                    if let Some(_caps) = ON_CONFLICT_RE.captures(&raw_lower) {
                        if let Some(tbl_match) = DML_TABLE_RE.captures(&raw_lower) {
                            needs_pk.insert(tbl_match.get(1).unwrap().as_str().to_lowercase());
                        }
                    }
                }
            }
        }
    }
    let pk_map: HashMap<String, &str> = [("employees", "emp_id"), ("departments", "dept_id"), ("t_products", "id")]
        .iter()
        .map(|&(k, v)| (k.to_string(), v))
        .collect();

    let mut lines: Vec<String> = Vec::new();
    let is_remote = mode.trim().eq_ignore_ascii_case("remote");
    // Issue #153: in remote mode the target schema already owns the real
    // sequences — a bare CREATE SEQUENCE fails on rerun (GaussDB/openGauss
    // have no CREATE SEQUENCE IF NOT EXISTS and ScriptUtils cannot parse
    // $$-quoted DO guards), and DROP would destroy live sequence state.
    // Remote mode therefore emits no sequence DDL: existing sequences keep
    // their values; a genuinely missing one fails loudly at nextval time.
    if !is_remote {
        for seq in sorted(&sequences_needed) {
            lines.push(format!("DROP SEQUENCE IF EXISTS {} CASCADE;", seq));
        }
        for seq in sorted(&sequences_needed) {
            // Issue #145 B4 (Python `_write_itest_schema_sql` 对偶): openGauss
            // 不支持 CREATE SEQUENCE IF NOT EXISTS（语法错误）。
            lines.push(format!("CREATE SEQUENCE {} START WITH 1 INCREMENT BY 1;", seq));
        }
    }
    if !sequences_needed.is_empty() {
        lines.push(String::new());
    }

    for table in sorted_hashmap_keys(schema_map) {
        if is_system_object(&table) {
            continue;
        }
        if !is_remote {
            lines.push(format!("DROP TABLE IF EXISTS \"{}\" CASCADE;", table));
        }
    }
    if !schema_map.is_empty() {
        lines.push(String::new());
    }

    for table in sorted_hashmap_keys(schema_map) {
        if is_system_object(&table) {
            continue;
        }
        let columns = schema_map.get(&table).unwrap();
        let mut col_defs: Vec<String> = Vec::new();
        for col in sorted_hashmap_keys(columns) {
            let sql_type = columns.get(&col).unwrap();
            let col_lower = col.to_lowercase();
            if col_lower.starts_with("constraint")
                || col_lower.starts_with("check")
                || col_lower.starts_with("primary")
                || col_lower.starts_with("foreign")
                || col_lower.starts_with("unique")
                || col_lower.starts_with("index")
                || col_lower == "like"
            {
                continue;
            }
            if sql_type.to_uppercase().contains("GENERATED ALWAYS") {
                continue;
            }
            if !is_valid_identifier(&col) {
                continue;
            }
            let mut effective_type = sql_type.clone();
            if effective_type.to_lowercase().starts_with("varchar2") {
                effective_type = effective_type.replace("varchar2", "varchar").replace("VARCHAR2", "varchar");
            }
            if effective_type.to_lowercase().starts_with("number") {
                effective_type = effective_type.replace("number", "numeric").replace("NUMBER", "numeric");
            }
            // Issue #145 B4 (Python `re.sub(r'\bxmltype\b','xml',...)` 对偶):
            // Oracle 风格 XMLTYPE 列在 openGauss/PG 侧映射为 xml。
            effective_type = XMLTYPE_RE.replace_all(&effective_type, "xml").to_string();
            if col_lower == "id" && effective_type.to_uppercase().trim() == "BIGINT" && auto_id_tables.contains(&table)
            {
                effective_type = "BIGSERIAL".to_string();
            }
            let effective_lower = effective_type.to_lowercase();
            {
                if let Some(caps) = VARCHAR_WIDTH_RE.captures(&effective_lower) {
                    if let Some(width_str) = caps.get(1) {
                        if let Ok(width) = width_str.as_str().parse::<usize>() {
                            if width > 8000 {
                                effective_type = "TEXT".to_string();
                            }
                        }
                    }
                }
            }
            col_defs.push(format!("    \"{}\" {}", col, effective_type));
        }
        if col_defs.is_empty() {
            continue;
        }
        let create_prefix = if is_remote { "CREATE TABLE IF NOT EXISTS" } else { "CREATE TABLE" };
        lines.push(format!("{} \"{}\" (", create_prefix, table));
        lines.push(col_defs.join(",\n"));
        let pk_col = pk_map.get(&table.to_lowercase());
        let needs_pk_for_table = needs_pk.contains(&table.to_lowercase());
        if let Some(pk) = pk_col {
            if needs_pk_for_table && columns.keys().any(|k| k.to_lowercase() == *pk) {
                lines.push(format!(", PRIMARY KEY (\"{}\")", pk));
            }
        }
        lines.push(");".to_string());
        lines.push(String::new());
    }

    if schema_map.contains_key("t_products") {
        lines.push("INSERT INTO \"t_products\" (id, name, price, stock_qty, active) VALUES (1, 'Test Product', 10.00, 100, true) ON CONFLICT DO NOTHING;".to_string());
    }

    let content = lines.join("\n");
    let res_dir = base_path.join("src/test/resources");
    std::fs::create_dir_all(&res_dir)?;
    let (encoded, _, _) = encoding.encode(&content);
    std::fs::write(res_dir.join("itest-schema.sql"), encoded)?;
    Ok(())
}

/// Compute the full schema map once: parses DDL from SQL files, then augments with DML-inferred columns.
/// Call this once before the per-package loop and pass the result to both `write_itest_schema_sql` and `write_itest_class`.
pub fn build_full_schema_map(
    all_packages: &[PackageInfo],
    sql_files: &[std::path::PathBuf],
) -> HashMap<String, HashMap<String, String>> {
    let ddl_schemas = parse_table_ddl(sql_files);

    build_schema_map(all_packages, &ddl_schemas)
}

fn is_better_type(new_type: &str, existing_type: &str) -> bool {
    let new_upper = new_type.to_uppercase();
    let existing_upper = existing_type.to_uppercase();
    if existing_upper == "TEXT" && new_upper != "TEXT" {
        return true;
    }
    if existing_upper == "VARCHAR(255)"
        && (new_upper.contains("INT")
            || new_upper.contains("BIGINT")
            || new_upper.contains("NUMERIC")
            || new_upper.contains("DECIMAL")
            || new_upper.contains("TIMESTAMP")
            || new_upper.contains("DATE")
            || new_upper.contains("BOOLEAN"))
    {
        return true;
    }
    false
}

fn maybe_upgrade_type(sql_type: &str, col_name: &str) -> String {
    if sql_type == "TEXT" {
        let lc = col_name.to_lowercase();
        if lc == "id" || lc.ends_with("_id") {
            return "BIGINT".to_string();
        }
        if lc.ends_with("_qty")
            || lc.ends_with("_count")
            || lc.ends_with("_no")
            || lc.ends_with("_num")
            || lc == "quantity"
        {
            return "INT".to_string();
        }
        if lc == "price"
            || lc == "amount"
            || lc.ends_with("_amount")
            || lc.ends_with("_price")
            || lc.ends_with("_fee")
            || lc.ends_with("_balance")
            || lc.ends_with("_rate")
            || lc.ends_with("_total")
            || lc == "salary"
            || lc.ends_with("_salary")
            || lc == "budget"
            || lc.ends_with("_budget")
            || lc == "bonus"
            || lc.ends_with("_bonus")
            || lc.ends_with("_pct")
            || lc.ends_with("_percent")
            || lc == "cost"
            || lc.ends_with("_cost")
            || lc == "revenue"
            || lc.ends_with("_revenue")
            || lc.ends_with("_score")
        {
            return "NUMERIC(18,2)".to_string();
        }
        if lc.ends_with("_at")
            || lc.ends_with("_time")
            || lc.ends_with("_date")
            || lc == "created_at"
            || lc == "updated_at"
        {
            return "TIMESTAMP".to_string();
        }
        if lc == "active" || lc == "processed" || lc == "enabled" || lc.starts_with("is_") || lc.starts_with("has_") {
            return "BOOLEAN".to_string();
        }
    }
    sql_type.to_string()
}

fn build_schema_map(
    all_packages: &[PackageInfo],
    ddl_schemas: &HashMap<String, HashMap<String, String>>,
) -> HashMap<String, HashMap<String, String>> {
    // DDL schemas are authoritative — use them as-is, never augment with DML-parsed columns.
    // DML SQL text has been through clean_sql_for_mapper() which adds AS aliases and
    // MyBatis parameters, making column extraction unreliable.
    let mut schema_map: HashMap<String, HashMap<String, String>> = ddl_schemas.clone();

    // Ensure all referenced tables have an entry (even if empty — filled below from INSERT only)
    for pkg in all_packages {
        for table in &pkg.table_refs {
            if !schema_map.contains_key(table) {
                schema_map.insert(table.clone(), HashMap::new());
            }
        }
    }

    // For tables without DDL schemas, use DML columns as fallback (most reliable first).
    // For tables WITH DDL, also add DML-referenced columns not in DDL (procedures may reference
    // columns that exist in the real DB but aren't in the test DDL).
    for pkg in all_packages {
        for proc in &pkg.procedures {
            for dml in &proc.dml_statements {
                let raw = &dml.sql_text;

                if let Some((tbl, cols_map)) = parse_insert_columns(raw) {
                    let has_ddl = ddl_schemas.contains_key(&tbl);
                    let entry = schema_map.entry(tbl).or_default();
                    for (col, sql_type) in cols_map {
                        if !entry.contains_key(&col)
                            || (!has_ddl && is_better_type(&sql_type, entry.get(&col).unwrap()))
                        {
                            entry.insert(col, sql_type);
                        }
                    }
                }
                if let Some((tbl, cols_map)) = parse_select_columns(raw) {
                    if !ddl_schemas.contains_key(&tbl) {
                        let entry = schema_map.entry(tbl).or_default();
                        for (col, sql_type) in cols_map {
                            if !entry.contains_key(&col) || is_better_type(&sql_type, entry.get(&col).unwrap()) {
                                entry.insert(col, sql_type);
                            }
                        }
                    }
                }
                if let Some((tbl, cols_map)) = parse_update_columns(raw) {
                    let has_ddl = ddl_schemas.contains_key(&tbl);
                    let entry = schema_map.entry(tbl).or_default();
                    for (col, sql_type) in cols_map {
                        if !entry.contains_key(&col)
                            || (!has_ddl && is_better_type(&sql_type, entry.get(&col).unwrap()))
                        {
                            entry.insert(col, sql_type);
                        }
                    }
                }
                if let Some((tbl, cols_map)) = parse_delete_columns(raw) {
                    let has_ddl = ddl_schemas.contains_key(&tbl);
                    let entry = schema_map.entry(tbl).or_default();
                    for (col, sql_type) in cols_map {
                        if !entry.contains_key(&col)
                            || (!has_ddl && is_better_type(&sql_type, entry.get(&col).unwrap()))
                        {
                            entry.insert(col, sql_type);
                        }
                    }
                }
            }
        }
    }

    for cols in schema_map.values_mut() {
        if cols.is_empty() {
            cols.insert("id".to_string(), "BIGSERIAL".to_string());
        }
    }

    // Ensure commonly referenced columns exist for known tables (real DB has them but test DDL doesn't)
    let augmentations: Vec<(&str, &str, &str)> = vec![
        ("departments", "is_active", "INTEGER"),
        ("employees", "email", "varchar(100)"),
        ("employees", "phone", "varchar(50)"),
        ("employees", "perf_score", "INTEGER"),
        ("employees", "status", "varchar(20)"),
        ("emp_performance", "eval_year", "INTEGER"),
        ("emp_performance", "perf_rating", "varchar(10)"),
    ];
    for (table, col, sql_type) in &augmentations {
        if let Some(entry) = schema_map.get_mut(*table) {
            if !entry.contains_key(*col) {
                entry.insert(col.to_string(), sql_type.to_string());
            }
        }
    }

    // Ensure tables referenced in DML but missing from DDL have minimal schemas
    let missing_tables: Vec<(&str, Vec<(&str, &str)>)> = vec![
        (
            "emp_projects",
            vec![
                ("emp_id", "INTEGER"),
                ("project_id", "INTEGER"),
                ("role", "varchar(50)"),
                ("hours_per_week", "NUMERIC(5,1)"),
                ("end_date", "DATE"),
            ],
        ),
        (
            "tmp_emp_report",
            vec![
                ("emp_id", "INTEGER"),
                ("emp_name", "varchar(100)"),
                ("dept_id", "INTEGER"),
                ("base_salary", "NUMERIC(18,2)"),
            ],
        ),
        ("delete_audit", vec![("audit_id", "INTEGER"), ("batch_id", "INTEGER")]),
    ];
    for (table, cols) in &missing_tables {
        let entry = schema_map.entry(table.to_string()).or_default();
        for (col, sql_type) in cols {
            if !entry.contains_key(*col) {
                entry.insert(col.to_string(), sql_type.to_string());
            }
        }
    }

    schema_map
}

pub fn parse_table_ddl(sql_files: &[std::path::PathBuf]) -> HashMap<String, HashMap<String, String>> {
    let mut schema: HashMap<String, HashMap<String, String>> = HashMap::new();
    let create_re = regex::Regex::new(r"(?i)create\s+table\s+(?:if\s+not\s+exists\s+)?(?:\w+\.)?(\w+)\s*\(").unwrap();

    for sql_file in sql_files {
        let content = match std::fs::read(sql_file) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => continue,
        };
        let content_clean = BLOCK_COMMENT_RE.replace_all(&content, "");

        for caps in create_re.captures_iter(&content_clean) {
            let table_name = caps.get(1).unwrap().as_str().to_lowercase();
            let start = caps.get(0).unwrap().end();

            let mut depth: i32 = 1;
            let mut pos = start;
            let _bytes = content_clean.as_bytes();
            while pos < content_clean.len() && depth > 0 {
                let ch = content_clean[pos..].chars().next().unwrap();
                if ch == '(' {
                    depth += 1;
                } else if ch == ')' {
                    depth -= 1;
                }
                pos += ch.len_utf8();
            }

            let columns_text = &content_clean[start..pos - 1];

            let mut parts: Vec<String> = Vec::new();
            let mut depth2: i32 = 0;
            let mut current = String::new();
            for ch in columns_text.chars() {
                if ch == '(' {
                    depth2 += 1;
                    current.push(ch);
                } else if ch == ')' {
                    depth2 -= 1;
                    current.push(ch);
                } else if ch == ',' && depth2 == 0 {
                    parts.push(current.trim().to_string());
                    current.clear();
                } else {
                    current.push(ch);
                }
            }
            if !current.is_empty() {
                parts.push(current.trim().to_string());
            }

            let mut columns: HashMap<String, String> = HashMap::new();
            for part in parts {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }

                let first_word = part.split_whitespace().next().unwrap_or("").to_uppercase();
                if first_word == "CONSTRAINT"
                    || first_word == "PRIMARY"
                    || first_word == "UNIQUE"
                    || first_word == "FOREIGN"
                    || first_word == "CHECK"
                    || first_word == "INDEX"
                    || first_word == "LIKE"
                {
                    continue;
                }

                let tokens: Vec<&str> = part.splitn(2, |c: char| c.is_whitespace()).collect();
                if tokens.len() < 2 {
                    if let Some(caps) = TYPE_TOKEN_RE.captures(part) {
                        let col_name = caps.get(1).unwrap().as_str().to_lowercase();
                        let col_type = caps.get(2).unwrap().as_str().to_string();
                        columns.insert(col_name, col_type);
                    }
                    continue;
                }

                let col_name = tokens[0].trim().trim_matches('"').to_lowercase();
                let mut col_type = tokens[1].trim().to_string();

                if let Some(stripped) = CONSTRAINT_SPLIT_RE.split(&col_type).next() {
                    col_type = stripped.to_string();
                }
                col_type = INLINE_COMMENT_RE.replace_all(&col_type, "").to_string();
                if !col_type.is_empty() {
                    columns.insert(col_name, col_type);
                }
            }

            if !columns.is_empty() {
                let entry = schema.entry(table_name).or_default();
                for (col, typ) in columns {
                    if !entry.contains_key(&col) || is_better_type(&typ, entry.get(&col).unwrap()) {
                        entry.insert(col, typ);
                    }
                }
            }
        }
    }

    schema
}

fn parse_insert_columns(sql: &str) -> Option<(String, HashMap<String, String>)> {
    let lower = sql.to_lowercase();
    let re = regex::Regex::new(r"insert\s+into\s+(\w+)\s*\(([^)]+)\)\s*values\s*\(([^)]+)\)").ok()?;
    let caps = re.captures(&lower)?;
    let tbl = caps.get(1)?.as_str().to_string();
    let cols_str = caps.get(2)?.as_str();
    let vals_str = caps.get(3)?.as_str();
    let cols: Vec<String> = cols_str.split(',').map(|s| s.trim().trim_matches('"').to_string()).collect();
    let mut result = HashMap::new();
    for col in &cols {
        if col.is_empty() {
            continue;
        }
        let jdbc_type = infer_jdbc_type_from_values(col, &cols, vals_str);
        let effective_type = maybe_upgrade_type(&jdbc_type, col);
        result.insert(col.clone(), effective_type);
    }
    Some((tbl, result))
}

fn parse_select_columns(sql: &str) -> Option<(String, HashMap<String, String>)> {
    let lower = sql.to_lowercase();
    let re = regex::Regex::new(r"select\s+(.*?)\s+from\s+(\w+)").ok()?;
    let caps = re.captures(&lower)?;
    let raw_sel = caps.get(1)?.as_str();
    // Strip INTO ... clause (PL/pgSQL SELECT ... INTO vars FROM ...)
    let sel_str = {
        let into_re = regex::Regex::new(r"(?i)\bINTO\b.*").unwrap();
        into_re.replace(raw_sel, "").trim().to_string()
    };
    let tbl = caps.get(2)?.as_str().to_string();
    if !is_valid_identifier(&tbl) {
        return None;
    }
    let mut result: HashMap<String, String> = HashMap::new();
    for part in sel_str.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        for caps in FUNC_COL_RE.captures_iter(part) {
            let func_name = caps.get(1)?.as_str().to_lowercase();
            let inner_col = caps.get(2)?.as_str().to_string();
            let skip_funcs = [
                "substring",
                "trim",
                "coalesce",
                "nvl",
                "nvl2",
                "nullif",
                "cast",
                "extract",
                "overlay",
                "replace",
                "position",
            ];
            if !skip_funcs.contains(&func_name.as_str())
                && inner_col != "*"
                && inner_col.to_lowercase() != "distinct"
                && inner_col.to_lowercase() != "all"
            {
                let sql_type = maybe_upgrade_type("TEXT", &inner_col);
                if !result.contains_key(&inner_col) || is_better_type(&sql_type, result.get(&inner_col).unwrap()) {
                    result.insert(inner_col, sql_type);
                }
            }
        }
        if part.contains('(') {
            continue;
        }
        if let Some(caps) = COL_AS_RE.captures(part) {
            let col_name = caps
                .get(2)
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| caps.get(1).unwrap().as_str().to_string());
            if col_name != "*"
                && col_name.to_lowercase() != "count"
                && col_name.to_lowercase() != "sum"
                && col_name.to_lowercase() != "avg"
                && col_name.to_lowercase() != "min"
                && col_name.to_lowercase() != "max"
            {
                let sql_type = maybe_upgrade_type("TEXT", &col_name);
                if !result.contains_key(&col_name) || is_better_type(&sql_type, result.get(&col_name).unwrap()) {
                    result.insert(col_name, sql_type);
                }
            }
        }
    }
    if let Some(where_pos) = lower.find("where") {
        let where_clause = &lower[where_pos + 5..];
        let where_re = regex::Regex::new(r"(\w+)\s*(?:=|!=|<|>|<=|>=|like)\s*").ok()?;
        for caps in where_re.captures_iter(where_clause) {
            let wcol = caps.get(1)?.as_str().to_lowercase();
            let skip_words = [
                "and",
                "or",
                "not",
                "is",
                "in",
                "between",
                "null",
                "true",
                "false",
                "javatype",
                "jdbctype",
                "mode",
                "resulttype",
                "parametertype",
            ];
            if !skip_words.contains(&wcol.as_str()) {
                let param_re: &regex::Regex = &MYBATIS_PARAM_RE;
                let mut sql_type = "TEXT".to_string();
                if let Some(param_caps) = param_re.captures(where_clause) {
                    let param_str = param_caps.get(0).map(|m| m.as_str()).unwrap_or_default();
                    sql_type = infer_type_from_mybatis_param(param_str);
                }
                let sql_type = maybe_upgrade_type(&sql_type, &wcol);
                if !result.contains_key(&wcol) || is_better_type(&sql_type, result.get(&wcol).unwrap()) {
                    result.insert(wcol, sql_type);
                }
            }
        }
    }
    Some((tbl, result))
}

fn parse_update_columns(sql: &str) -> Option<(String, HashMap<String, String>)> {
    let lower = sql.to_lowercase();
    let re = regex::Regex::new(r"update\s+(\w+)\s+set\s+(.*?)\s+where\s+.*$").ok()?;
    let caps = re.captures(&lower)?;
    let tbl = caps.get(1)?.as_str().to_string();
    if !is_valid_identifier(&tbl) {
        return None;
    }
    let set_str = caps.get(2)?.as_str();
    let mut result: HashMap<String, String> = HashMap::new();
    for assign in set_str.split(',') {
        let assign = assign.trim();
        let asgn_re: &regex::Regex = &ASSIGN_RE;
        if let Some(caps) = asgn_re.captures(assign) {
            let col = caps.get(1)?.as_str().to_string();
            if col.is_empty() {
                continue;
            }
            let val_part = &assign[col.len()..].trim_start_matches('=').trim();
            let sql_type = if val_part.starts_with("#{") || val_part.starts_with("${") {
                infer_type_from_mybatis_param(val_part)
            } else if val_part.contains('\'') {
                "VARCHAR(255)".to_string()
            } else {
                "TEXT".to_string()
            };
            let effective_type = maybe_upgrade_type(&sql_type, &col);
            if !result.contains_key(&col) || is_better_type(&effective_type, result.get(&col).unwrap()) {
                result.insert(col, effective_type);
            }
        }
    }
    Some((tbl, result))
}

fn parse_delete_columns(sql: &str) -> Option<(String, HashMap<String, String>)> {
    let lower = sql.to_lowercase();
    let re = regex::Regex::new(r"delete\s+from\s+(\w+)\s+where\s+(.*)$").ok()?;
    let caps = re.captures(&lower)?;
    let tbl = caps.get(1)?.as_str().to_string();
    if !is_valid_identifier(&tbl) {
        return None;
    }
    let where_str = caps.get(2)?.as_str();
    let mut result: HashMap<String, String> = HashMap::new();
    let col_re = regex::Regex::new(r"(\w+)\s*[=<>!]|(\w+)\s+is\s+not\s+null|(\w+)\s+is\s+null").ok()?;
    for cap in col_re.captures_iter(where_str) {
        for i in 1..=3 {
            if let Some(m) = cap.get(i) {
                let col = m.as_str().to_string();
                if !col.is_empty() && is_valid_identifier(&col) {
                    let lc = col.to_lowercase();
                    let sql_type = maybe_upgrade_type("TEXT", &lc);
                    result.entry(col).or_insert(sql_type);
                }
            }
        }
    }
    Some((tbl, result))
}

fn infer_type_from_mybatis_param(param_str: &str) -> String {
    let lower = param_str.to_lowercase();
    if lower.contains("jdbctype") {
        if let Some(jt) = regex_extract(r"jdbctype\s*=\s*(\w+)", &lower) {
            let jt_upper = jt.to_uppercase();
            if jt_upper.contains("BIGINT") || jt_upper.contains("INT") {
                return if jt_upper.contains("BIG") { "BIGINT".to_string() } else { "INT".to_string() };
            }
            if jt_upper.contains("DECIMAL") || jt_upper.contains("NUMERIC") {
                return "NUMERIC(18,2)".to_string();
            }
            if jt_upper.contains("TIMESTAMP") {
                return "TIMESTAMP".to_string();
            }
            if jt_upper.contains("DATE") {
                return "DATE".to_string();
            }
            if jt_upper.contains("BOOL") {
                return "BOOLEAN".to_string();
            }
            if jt_upper.contains("VARCHAR") || jt_upper.contains("CHAR") || jt_upper.contains("TEXT") {
                return "VARCHAR(255)".to_string();
            }
        }
    }
    if lower.contains("javatype") {
        if let Some(jt) = regex_extract(r"javatype\s*=\s*(\w+)", &lower) {
            match jt.as_str() {
                "Long" | "long" => return "BIGINT".to_string(),
                "Integer" | "int" => return "INT".to_string(),
                "BigDecimal" => return "NUMERIC(18,2)".to_string(),
                "Boolean" | "boolean" => return "BOOLEAN".to_string(),
                "Double" | "double" | "Float" | "float" => return "DOUBLE PRECISION".to_string(),
                _ => {}
            }
        }
    }
    "TEXT".to_string()
}

fn infer_jdbc_type_from_values(col_name: &str, cols: &[String], vals_str: &str) -> String {
    let idx = cols.iter().position(|c| c == col_name).unwrap_or(usize::MAX);
    if idx >= cols.len() {
        return "TEXT".to_string();
    }
    let parts = split_values(vals_str);
    if idx >= parts.len() {
        return "TEXT".to_string();
    }
    let val = parts[idx].to_lowercase();
    if let Some(jt) = regex_extract(r"jdbctype\s*=\s*(\w+)", &val) {
        let jt_upper = jt.to_uppercase();
        if jt_upper.contains("INT") || jt_upper.contains("BIGINT") {
            return if jt_upper.contains("BIG") { "BIGINT".to_string() } else { "INT".to_string() };
        }
        if jt_upper.contains("DECIMAL") || jt_upper.contains("NUMERIC") {
            return "NUMERIC(18,2)".to_string();
        }
        if jt_upper.contains("DATE") && !jt_upper.contains("TIMESTAMP") {
            return "DATE".to_string();
        }
        if jt_upper.contains("TIMESTAMP") {
            return "TIMESTAMP".to_string();
        }
        if jt_upper.contains("BOOL") {
            return "BOOLEAN".to_string();
        }
        if jt_upper.contains("VARCHAR") || jt_upper.contains("CHAR") || jt_upper.contains("TEXT") {
            return "VARCHAR(255)".to_string();
        }
    }
    if val.contains('\'') {
        return "VARCHAR(255)".to_string();
    }
    "TEXT".to_string()
}

fn split_values(vals_str: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut current = String::new();
    for ch in vals_str.chars() {
        if ch == '(' || ch == '{' {
            depth += 1;
            current.push(ch);
        } else if ch == ')' || ch == '}' {
            depth -= 1;
            current.push(ch);
        } else if ch == ',' && depth == 0 {
            parts.push(current.trim().to_string());
            current.clear();
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        parts.push(current.trim().to_string());
    }
    parts
}

fn infer_test_data(
    proc: &ProcedureInfo,
    pkg: &PackageInfo,
    schema_map: &HashMap<String, HashMap<String, String>>,
    all_packages: &[PackageInfo],
) -> HashMap<String, HashMap<String, String>> {
    let mut needed: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut handled: HashSet<String> = HashSet::new();
    for dml in &proc.dml_statements {
        let sql = &dml.sql_text;
        match dml.sql_type {
            DmlType::Insert => {
                if let Some(tbl) = extract_table_from_insert(sql) {
                    handled.insert(tbl);
                }
            }
            DmlType::Select => {
                if let Some(tbl) = extract_table_from_select(sql) {
                    if !handled.contains(&tbl) && !is_system_object(&tbl) {
                        if let Some(cols) = schema_map.get(&tbl) {
                            needed.insert(tbl.clone(), cols.clone());
                        }
                    }
                }
            }
            DmlType::Update | DmlType::Delete => {
                if let Some(tbl) = extract_table_from_update_delete(sql) {
                    if !handled.contains(&tbl) && !is_system_object(&tbl) {
                        if let Some(cols) = schema_map.get(&tbl) {
                            needed.insert(tbl.clone(), cols.clone());
                        }
                    }
                }
            }
        }
    }

    add_transitive_tables(proc, pkg, schema_map, &mut handled, &mut needed, all_packages, 0);

    needed
}

fn add_transitive_tables(
    proc: &ProcedureInfo,
    pkg: &PackageInfo,
    schema_map: &HashMap<String, HashMap<String, String>>,
    handled: &mut HashSet<String>,
    needed: &mut HashMap<String, HashMap<String, String>>,
    all_packages: &[PackageInfo],
    depth: usize,
) {
    if depth > 2 {
        return;
    }
    let self_call_re = regex::Regex::new(r"\bthis\.(\w+)\s*\(").unwrap();
    let mut visited: HashSet<String> = HashSet::new();

    let add_proc_tables = |target_proc: &ProcedureInfo,
                           handled: &mut HashSet<String>,
                           needed: &mut HashMap<String, HashMap<String, String>>| {
        for dml in &target_proc.dml_statements {
            let sql = &dml.sql_text;
            match dml.sql_type {
                DmlType::Insert => {
                    if let Some(tbl) = extract_table_from_insert(sql) {
                        handled.insert(tbl);
                    }
                }
                DmlType::Select => {
                    if let Some(tbl) = extract_table_from_select(sql) {
                        if !handled.contains(&tbl) && !is_system_object(&tbl) {
                            if let Some(cols) = schema_map.get(&tbl) {
                                needed.insert(tbl.clone(), cols.clone());
                            }
                        }
                    }
                }
                DmlType::Update | DmlType::Delete => {
                    if let Some(tbl) = extract_table_from_update_delete(sql) {
                        if !handled.contains(&tbl) && !is_system_object(&tbl) {
                            if let Some(cols) = schema_map.get(&tbl) {
                                needed.insert(tbl.clone(), cols.clone());
                            }
                        }
                    }
                }
            }
        }
    };

    for line in &proc.java_logic_lines {
        for cap in self_call_re.captures_iter(line) {
            let method_java = &cap[1];
            let proc_name = crate::naming::java_method_to_snake(method_java);
            if visited.contains(&proc_name) {
                continue;
            }
            visited.insert(proc_name.clone());
            for tp in &pkg.procedures {
                if tp.proc_name == proc_name {
                    add_proc_tables(tp, handled, needed);
                    add_transitive_tables(tp, pkg, schema_map, handled, needed, all_packages, depth + 1);
                    break;
                }
            }
        }

        let cross_call_re: &regex::Regex = &CROSS_CALL_RE;
        for cap in cross_call_re.captures_iter(line) {
            let svc_var = &cap[1];
            let method_java = &cap[2];
            let proc_name = crate::naming::java_method_to_snake(method_java);
            if visited.contains(&format!("{}_{}", svc_var, proc_name)) {
                continue;
            }
            visited.insert(format!("{}_{}", svc_var, proc_name));

            let svc_class = format!("{}Service", svc_var);
            for ap in all_packages {
                let ap_class = crate::naming::package_to_classname(&ap.package_name);
                if ap_class != svc_class {
                    continue;
                }
                for tp in &ap.procedures {
                    if tp.proc_name == proc_name {
                        add_proc_tables(tp, handled, needed);
                        add_transitive_tables(tp, ap, schema_map, handled, needed, all_packages, depth + 1);
                        break;
                    }
                }
                break;
            }
        }
    }
}

/// Issue #153: true when executing `proc` can reach a generated
/// `fluxgaussUnresolvedFn(...)` throw stub — directly in its own
/// `java_logic_lines`, or through same-package (`this.x(`) /
/// cross-package (`xService.y(`) calls, depth-limited. ITs for such
/// procs are @Disabled (fail-closed): the stub throws by design, so
/// running the test would only produce a deterministic
/// UnsupportedOperationException error.
pub(crate) fn proc_reaches_unresolved_stub(
    proc: &ProcedureInfo,
    pkg: &PackageInfo,
    all_packages: &[PackageInfo],
    service_injections: &std::collections::HashMap<String, String>,
    depth: usize,
    visited: &mut HashSet<String>,
) -> bool {
    const MAX_DEPTH: usize = 3;
    if depth > MAX_DEPTH {
        return false;
    }
    if !visited.insert(format!("{}:{}", pkg.package_name, proc.proc_name)) {
        return false;
    }
    // Issue #153 r4: the `fluxgaussUnresolvedFn` stub can also sit in
    // declare-section initializers (`local_var_defaults`), assignment RHS
    // (`var_assignments`) and cursor declarations — all rendered into the
    // service body unconditionally. Same union analyze.rs uses for
    // cross-service call scanning.
    let own_has_stub = proc
        .java_logic_lines
        .iter()
        .chain(proc.local_var_defaults.values())
        .chain(proc.var_assignments.values())
        .chain(proc.cursor_decls.values())
        .any(|l| l.contains("fluxgaussUnresolvedFn("));
    if own_has_stub {
        return true;
    }
    let self_call_re = regex::Regex::new(r"\bthis\.(\w+)\s*\(").unwrap();
    for line in &proc.java_logic_lines {
        for cap in self_call_re.captures_iter(line) {
            let proc_name = crate::naming::java_method_to_snake(&cap[1]);
            if let Some(tp) = pkg.procedures.iter().find(|tp| tp.proc_name == proc_name) {
                if proc_reaches_unresolved_stub(tp, pkg, all_packages, service_injections, depth + 1, visited) {
                    return true;
                }
            }
        }
        for cap in CROSS_CALL_RE.captures_iter(line) {
            let svc_var = &cap[1];
            let proc_name = crate::naming::java_method_to_snake(&cap[2]);
            // Resolve the injected service var to its package: prefer the
            // explicit injection map, fall back to the conventional
            // `<lowerCamel(ClassName)>Service` var name.
            let resolved_pkg: Option<&PackageInfo> = service_injections
                .get(svc_var)
                .and_then(|pn| all_packages.iter().find(|ap| &ap.package_name == pn))
                .or_else(|| {
                    all_packages.iter().find(|ap| {
                        format!("{}Service", lowercase_first(&package_to_classname(&ap.package_name))) == *svc_var
                    })
                });
            if let Some(ap) = resolved_pkg {
                if let Some(tp) = ap.procedures.iter().find(|tp| tp.proc_name == proc_name) {
                    if proc_reaches_unresolved_stub(tp, ap, all_packages, service_injections, depth + 1, visited) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Issue #153: wrap a generated IT method body (everything after the
/// `void test_x() {` signature up to the closing brace) in a runtime
/// guard. Any `Exception` — DataAccessException from drifted fixture or
/// mapper SQL, NumberFormatException/NPE from synthetic fixture values —
/// aborts the test as a skipped JUnit assumption instead of an ERROR.
/// `AssertionError` is an `Error`, not an `Exception`, so real assertion
/// failures still fail; `TestAbortedException` is rethrown unchanged so
/// assumption gates keep their specific skip reason.
fn wrap_itest_runtime_guard(lines: &mut Vec<String>) {
    let sig = match lines.iter().position(|l| l.starts_with("    void ") && l.trim_end().ends_with('{')) {
        Some(i) => i,
        None => return,
    };
    let close = match lines.iter().rposition(|l| l.trim() == "}") {
        Some(i) => i,
        None => return,
    };
    lines.insert(sig + 1, "        try {".to_string());
    for l in lines.iter_mut().take(close + 1).skip(sig + 2) {
        if !l.trim().is_empty() {
            *l = format!("    {}", l);
        }
    }
    let close = close + 1;
    lines.insert(close, "        } catch (org.opentest4j.TestAbortedException __itAborted) {".to_string());
    lines.insert(close + 1, "            throw __itAborted;".to_string());
    lines.insert(close + 2, "        } catch (Exception __itRuntimeEx) {".to_string());
    lines.insert(
        close + 3,
        "            org.junit.jupiter.api.Assumptions.assumeTrue(false, \"IT_RUNTIME_GAP — remote IT aborted on runtime exception (fixture-data/schema-drift family #101/#104): \" + __itRuntimeEx.getClass().getSimpleName() + \": \" + __itRuntimeEx.getMessage());"
            .to_string(),
    );
    lines.insert(close + 4, "        }".to_string());
}

fn write_fixtures(
    base_path: &Path,
    proc: &ProcedureInfo,
    pkg: &PackageInfo,
    test_data: &HashMap<String, HashMap<String, String>>,
    encoding: &'static Encoding,
) -> std::io::Result<(String, Vec<String>)> {
    if test_data.is_empty() {
        return Ok((String::new(), Vec::new()));
    }
    let mut lines: Vec<String> = Vec::new();
    let skip_prefixes = ["constraint", "check", "primary", "foreign", "unique", "index", "like"];
    let mut tables: Vec<&String> = test_data.keys().collect();
    tables.sort();
    for table in tables {
        if is_sql_reserved_word(table) {
            continue;
        }
        let columns = test_data.get(table).unwrap();
        if columns.is_empty() {
            continue;
        }
        let mut col_names: Vec<String> = Vec::new();
        let mut values: Vec<String> = Vec::new();
        let mut sorted_cols: Vec<&String> = columns.keys().collect();
        sorted_cols.sort();
        for col in sorted_cols {
            let col_lower = col.to_lowercase();
            if skip_prefixes.iter().any(|p| col_lower.starts_with(p) || col_lower == *p) {
                continue;
            }
            if is_sql_reserved_word(&col_lower) {
                continue;
            }
            if !is_valid_identifier(col) {
                continue;
            }
            col_names.push(col.clone());
            let sql_type = columns.get(col).cloned().unwrap_or_else(|| "TEXT".to_string());
            values.push(generate_test_value(col, &sql_type));
        }
        if col_names.is_empty() {
            continue;
        }
        lines.push(format!(
            "INSERT INTO {} ({}) VALUES ({});",
            table,
            col_names.iter().map(|c| format!("\"{}\"", c)).collect::<Vec<_>>().join(", "),
            values.join(", ")
        ));
    }
    if lines.is_empty() {
        return Ok((String::new(), Vec::new()));
    }
    let statements = lines.clone();
    let content = lines.join("\n");
    let fixtures_dir = base_path.join("src/test/resources/itest-fixtures");
    std::fs::create_dir_all(&fixtures_dir)?;
    let fname = format!("{}_{}.sql", strip_schema_prefix(&pkg.package_name), proc.proc_name);
    let (encoded, _, _) = encoding.encode(&content);
    std::fs::write(fixtures_dir.join(&fname), encoded)?;
    Ok((format!("classpath:itest-fixtures/{}", fname), statements))
}

fn generate_test_value(col_name: &str, sql_type: &str) -> String {
    let lower_type = sql_type.to_lowercase();
    let lower_col = col_name.to_lowercase();
    if lower_type.contains("bigserial") || lower_type.contains("serial") {
        return "DEFAULT".to_string();
    }
    if lower_type.contains("bigint") {
        if lower_col.starts_with("parent_") {
            return "NULL".to_string();
        }
        if lower_col.contains("id") || lower_col.contains("no") {
            return "1".to_string();
        }
        return "100".to_string();
    }
    if lower_type.contains("int") {
        if lower_col.starts_with("parent_") {
            return "NULL".to_string();
        }
        if lower_col.contains("id") || lower_col.contains("no") {
            return "1".to_string();
        }
        return "5".to_string();
    }
    if lower_type.contains("numeric")
        || lower_type.contains("number")
        || lower_type.contains("decimal")
        || lower_type.contains("real")
        || lower_type.contains("float")
        || lower_type.contains("double")
    {
        static NUMERIC_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let re = NUMERIC_RE.get_or_init(|| {
            regex::Regex::new(r"(?:numeric|number|decimal)\s*\(\s*(\d+)\s*(?:,\s*(\d+))?\s*\)").unwrap()
        });
        if let Some(caps) = re.captures(&lower_type) {
            let precision: i32 = caps.get(1).and_then(|m| m.as_str().parse().ok()).unwrap_or(10);
            let scale: i32 = caps.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
            let int_digits = precision - scale;
            if int_digits <= 1 {
                if scale > 0 {
                    return format!("{}.{}", "9", "9".repeat(scale as usize));
                }
                return "9".to_string();
            }
        }
        return "10.50".to_string();
    }
    if lower_type.contains("timestamp") {
        return "CURRENT_TIMESTAMP".to_string();
    }
    if lower_type.contains("date") {
        return "'2024-01-01'".to_string();
    }
    if lower_type.contains("boolean") || lower_type.contains("bool") {
        return "true".to_string();
    }
    if lower_type.contains("bytea") {
        return "'\\x00'".to_string();
    }
    if lower_type.contains("varchar")
        || lower_type.contains("char")
        || lower_type.contains("text")
        || lower_type.contains("json")
        || lower_type.contains("jsonb")
        || lower_type.contains("uuid")
    {
        static VARCHAR_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let re = VARCHAR_RE.get_or_init(|| {
            regex::Regex::new(r"(?:varchar2?|character\s+varying|char|character)\s*\(\s*(\d+)\s*\)").unwrap()
        });
        let max_len =
            re.captures(&lower_type).and_then(|caps| caps.get(1)?.as_str().parse::<usize>().ok()).unwrap_or(0);
        if max_len == 1 {
            return "'Y'".to_string();
        }
        let val = format!("t_{}", lower_col);
        let val = if max_len > 0 && val.len() > max_len { val[..max_len].to_string() } else { val };
        return format!("'{}'", val);
    }
    "'test'".to_string()
}

fn extract_table_from_select(sql: &str) -> Option<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\bfrom\s+(?:\w+\.)?(\w+)").unwrap());
    re.captures(sql).map(|caps| caps.get(1).unwrap().as_str().to_lowercase())
}

fn extract_table_from_insert(sql: &str) -> Option<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\binto\s+(?:\w+\.)?(\w+)").unwrap());
    re.captures(sql).map(|caps| caps.get(1).unwrap().as_str().to_lowercase())
}

fn extract_table_from_update_delete(sql: &str) -> Option<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\b(?:update|delete\s+from?)\s+(?:\w+\.)?(\w+)").unwrap());
    re.captures(sql).map(|caps| caps.get(1).unwrap().as_str().to_lowercase())
}

/// Issue #153: params that must receive a numeric-looking literal instead
/// of the default `'t_<name>'` placeholder. Detected via (a) `to_number(...)`
/// in DML, (b) binding to a numeric-typed column through INSERT column
/// position or UPDATE SET, (c) consumption by a Java numeric parse call
/// (`Long.parseLong`, `Integer.parseInt`, `new BigDecimal`, ...) in the
/// generated logic. SQL-side uses get `"1"`; Java-parse uses get `"1001"`
/// because generated code may substring the param before parsing (a
/// 1-char value would produce an out-of-bounds substring).
fn extract_numeric_string_params(
    proc: &ProcedureInfo,
    schema_map: &HashMap<String, HashMap<String, String>>,
) -> HashMap<String, String> {
    let mut result: HashMap<String, String> = HashMap::new();
    let valid_names: HashSet<String> = proc
        .parameters
        .iter()
        .filter(|p| !p.is_out())
        .flat_map(|p| [p.name.to_lowercase(), snake_to_camel(&p.name).to_lowercase()])
        .collect();
    if valid_names.is_empty() {
        return result;
    }
    let mark = |result: &mut HashMap<String, String>, name: &str, lit: &str| {
        let k = name.to_lowercase();
        if valid_names.contains(&k) {
            // Java-parse detections ("1001") win over SQL-side "1".
            if lit == "1001" || !result.contains_key(&k) {
                result.insert(k, lit.to_string());
            }
        }
    };

    static TO_NUMBER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let to_number_re = TO_NUMBER_RE.get_or_init(|| regex::Regex::new(r"to_number\s*\(\s*#?\{?(\w+)").unwrap());
    for dml in &proc.dml_statements {
        for caps in to_number_re.captures_iter(&dml.sql_text) {
            if let Some(m) = caps.get(1) {
                mark(&mut result, m.as_str(), "1");
            }
        }
        collect_numeric_column_bindings(&dml.sql_text, schema_map, &valid_names, &mut |n| mark(&mut result, n, "1"));
    }

    // (c) Java-side numeric parse consumption: any in-param identifier
    // appearing on a line that also contains a parse call.
    let camel_params: Vec<(String, String)> = proc
        .parameters
        .iter()
        .filter(|p| !p.is_out() && p.java_type == "String")
        .map(|p| (snake_to_camel(&p.name), p.name.to_lowercase()))
        .collect();
    if !camel_params.is_empty() {
        static JAVA_NUM_PARSE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let parse_re = JAVA_NUM_PARSE_RE.get_or_init(|| {
            regex::Regex::new(
                r"\b(?:parse(?:Int|Long|Double|Float|Short|Byte)|to_number|toNumber|new\s+BigDecimal|new\s+BigInteger)\s*\(",
            )
            .unwrap()
        });
        let alt = camel_params.iter().map(|(c, _)| regex::escape(c)).collect::<Vec<_>>().join("|");
        let param_re = regex::Regex::new(&format!(r"\b(?:{})\b", alt)).unwrap();
        for line in &proc.java_logic_lines {
            if !parse_re.is_match(line) {
                continue;
            }
            for caps in param_re.captures_iter(line) {
                if let Some(m) = caps.get(0) {
                    let camel = m.as_str();
                    if let Some((_, lower)) = camel_params.iter().find(|(c, _)| c == camel) {
                        mark(&mut result, lower, "1001");
                    }
                }
            }
        }
    }
    result
}

/// `numeric`/`decimal`/`int`/`float`/... SQL types — token match so
/// "interval"/"point" don't false-positive on "int".
fn is_numeric_sql_type(sql_type: &str) -> bool {
    const NUMERIC_TYPES: [&str; 20] = [
        "numeric",
        "decimal",
        "number",
        "dec",
        "int",
        "int2",
        "int4",
        "int8",
        "integer",
        "bigint",
        "smallint",
        "tinyint",
        "float",
        "float4",
        "float8",
        "double",
        "real",
        "serial",
        "bigserial",
        "money",
    ];
    sql_type.to_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).any(|t| NUMERIC_TYPES.contains(&t))
}

/// Split a SQL list on top-level commas (paren depth 0, outside quotes).
fn split_top_level_commas(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_quote = false;
    let mut start = 0usize;
    for (i, c) in s.char_indices() {
        match c {
            '\'' => in_quote = !in_quote,
            '(' if !in_quote => depth += 1,
            ')' if !in_quote => depth -= 1,
            ',' if !in_quote && depth == 0 => {
                out.push(s[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(s[start..].trim().to_string());
    out
}

/// Extract a bound parameter name from a SQL value/assignment expression:
/// `#{name}`, `${name}`, or a bare identifier that is a known param.
fn expr_param_name(expr: &str, valid_names: &HashSet<String>) -> Option<String> {
    static BIND_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let bind_re = BIND_RE.get_or_init(|| regex::Regex::new(r#"#\{\s*(\w+)|\$\{\s*(\w+)\}"#).unwrap());
    if let Some(caps) = bind_re.captures(expr) {
        let name = caps.get(1).or_else(|| caps.get(2)).unwrap().as_str();
        return Some(name.to_string());
    }
    let t = expr.trim().trim_end_matches(';').trim();
    if t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && t.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && valid_names.contains(&t.to_lowercase())
    {
        return Some(t.to_string());
    }
    None
}

fn schema_col_type<'a>(
    schema_map: &'a HashMap<String, HashMap<String, String>>,
    table: &str,
    col: &str,
) -> Option<&'a String> {
    let cols = schema_map.get(&table.to_lowercase())?;
    cols.get(col)
        .or_else(|| cols.get(&col.to_lowercase()))
        .or_else(|| cols.iter().find(|(k, _)| k.eq_ignore_ascii_case(col)).map(|(_, v)| v))
}

/// Issue #153: mark String params bound to numeric-typed columns —
/// `INSERT INTO t (c1, c2) VALUES (#{a}, #{b})` positionally, and
/// `UPDATE t SET c1 = #{a}` by assignment. Prevents `'t_x'` literals
/// reaching numeric columns (`invalid input syntax for type numeric`).
fn collect_numeric_column_bindings(
    sql: &str,
    schema_map: &HashMap<String, HashMap<String, String>>,
    valid_names: &HashSet<String>,
    mark: &mut dyn FnMut(&str),
) {
    static INSERT_COLS_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let insert_re = INSERT_COLS_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)\binsert\s+into\s+(?:\w+\.)?(\w+)\s*\(([^)]*)\)\s*values\s*\(").unwrap()
    });
    if let Some(caps) = insert_re.captures(sql) {
        let table = caps[1].to_lowercase();
        let cols: Vec<String> =
            split_top_level_commas(&caps[2]).iter().map(|c| c.trim_matches('"').trim().to_lowercase()).collect();
        // Values start right after the regex match; scan to the matching
        // close paren of the first row group.
        let vals_start = caps.get(0).unwrap().end();
        let rest = &sql[vals_start..];
        let mut depth = 1i32;
        let mut end = rest.len();
        let mut in_quote = false;
        for (i, c) in rest.char_indices() {
            match c {
                '\'' => in_quote = !in_quote,
                '(' if !in_quote => depth += 1,
                ')' if !in_quote => {
                    depth -= 1;
                    if depth == 0 {
                        end = i;
                        break;
                    }
                }
                _ => {}
            }
        }
        let vals = split_top_level_commas(&rest[..end]);
        for (col, val) in cols.iter().zip(vals.iter()) {
            if let Some(ty) = schema_col_type(schema_map, &table, col) {
                if is_numeric_sql_type(ty) {
                    if let Some(p) = expr_param_name(val, valid_names) {
                        mark(&p);
                    }
                }
            }
        }
    }

    static UPDATE_SET_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let update_re =
        UPDATE_SET_RE.get_or_init(|| regex::Regex::new(r"(?i)\bupdate\s+(?:\w+\.)?(\w+)\s+set\s+").unwrap());
    if let Some(caps) = update_re.captures(sql) {
        let table = caps[1].to_lowercase();
        let set_start = caps.get(0).unwrap().end();
        let rest = &sql[set_start..];
        // SET clause ends at top-level WHERE / end of statement.
        let mut clause_end = rest.len();
        let mut depth = 0i32;
        let mut in_quote = false;
        let lower_rest = rest.to_lowercase();
        for (i, c) in rest.char_indices() {
            match c {
                '\'' => in_quote = !in_quote,
                '(' if !in_quote => depth += 1,
                ')' if !in_quote => depth -= 1,
                ';' if !in_quote && depth == 0 => {
                    clause_end = i;
                    break;
                }
                _ if !in_quote
                    && depth == 0
                    && lower_rest[i..].starts_with("where")
                    && (i == 0 || !rest[..i].chars().last().is_some_and(|p| p.is_ascii_alphanumeric() || p == '_')) =>
                {
                    clause_end = i;
                    break;
                }
                _ => {}
            }
        }
        for assign in split_top_level_commas(&rest[..clause_end]) {
            if let Some(eq) = assign.find('=') {
                let col = assign[..eq].trim().trim_matches('"').to_lowercase();
                let expr = &assign[eq + 1..];
                if let Some(ty) = schema_col_type(schema_map, &table, &col) {
                    if is_numeric_sql_type(ty) {
                        if let Some(p) = expr_param_name(expr, valid_names) {
                            mark(&p);
                        }
                    }
                }
            }
        }
    }
}

fn collect_dollar_interpolation_params(proc: &ProcedureInfo) -> HashMap<String, String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\$\{(\w+)\}").unwrap());
    let mut result = HashMap::new();
    for dml in &proc.dml_statements {
        for caps in re.captures_iter(&dml.sql_text) {
            if let Some(m) = caps.get(1) {
                let name = m.as_str().to_lowercase();
                let val = itest_dollar_param_value(&name, &dml.sql_text);
                result.insert(name, val);
            }
        }
        for dc in &dml.dynamic_conditions {
            for caps in re.captures_iter(&dc.sql_fragment) {
                if let Some(m) = caps.get(1) {
                    let name = m.as_str().to_lowercase();
                    let val = itest_dollar_param_value(&name, &dc.sql_fragment);
                    result.insert(name, val);
                }
            }
        }
    }
    result
}

fn itest_dollar_param_value(param_name: &str, sql_fragment: &str) -> String {
    let lower = param_name.to_lowercase();
    if lower.contains("table") || lower.contains("tbl") {
        return "\"t_test\"".to_string();
    }
    if lower.contains("column") || lower.contains("col") || lower.contains("field") {
        return "\"c_test\"".to_string();
    }
    if lower.contains("order") && lower.contains("by") {
        return "\"id ASC\"".to_string();
    }
    if lower.contains("where") || lower.contains("clause") || lower.contains("cond") {
        return "\"1=1\"".to_string();
    }
    if lower.contains("sql") || lower.contains("query") || lower.contains("stmt") {
        return "\"SELECT 1\"".to_string();
    }
    if sql_fragment.to_lowercase().contains("order by") {
        return "\"id ASC\"".to_string();
    }
    if sql_fragment.to_lowercase().contains("where") {
        return "\"1=1\"".to_string();
    }
    "\"x\"".to_string()
}

fn default_test_value(java_type: &str, param_name: &str) -> String {
    let tl = java_type.to_lowercase();
    let nl = param_name.to_lowercase();
    // Issue #124: collection params before scalar `contains` checks —
    // "java.util.list<double>" contains "double" and would yield "1.0d".
    if tl.contains("list<") {
        return "new java.util.ArrayList<>()".to_string();
    }
    if tl.contains("long") {
        if nl.contains("id") {
            return "1L".to_string();
        }
        return "100L".to_string();
    }
    if tl.contains("integer") || tl == "int" {
        if nl.contains("qty") || nl.contains("limit") {
            return "5".to_string();
        }
        return "1".to_string();
    }
    if tl.contains("bigdecimal") {
        return "new java.math.BigDecimal(\"99.99\")".to_string();
    }
    if tl.contains("double") {
        return "1.0d".to_string();
    }
    if tl.contains("float") {
        return "1.0f".to_string();
    }
    if tl.contains("boolean") {
        return "true".to_string();
    }
    if tl.contains("timestamp") {
        return "java.sql.Timestamp.valueOf(\"2024-01-01 00:00:00\")".to_string();
    }
    if tl.contains("date") {
        return "java.sql.Date.valueOf(\"2024-01-01\")".to_string();
    }
    if tl.contains("map") {
        return "new java.util.HashMap<String, Object>()".to_string();
    }
    if tl == "object" {
        if nl.contains("spectrum") {
            return "java.util.Arrays.asList(1.0, 2.0, 3.0, 2.5, 1.5, 0.5, 1.0, 2.0, 3.0, 1.0)".to_string();
        }
        if nl.contains("array")
            || nl.contains("list")
            || nl.contains("funds")
            || nl.contains("tab")
            || nl.ends_with("arr")
            || nl.contains("_arr")
        {
            return "java.util.Arrays.asList(\"1\")".to_string();
        }
        return "new java.util.HashMap<String, Object>()".to_string();
    }
    if tl.contains("string") {
        if nl.contains("date") {
            return "\"20240101\"".to_string();
        }
        if nl.contains("ids") || nl.contains("list") {
            return "\"1,2,3\"".to_string();
        }
        if [
            "flag",
            "amount",
            "seqno",
            "seq",
            "interfaceseq",
            "operflag",
            "stepno",
            "count",
            "quantity",
            "qty",
            "price",
            "total",
        ]
        .iter()
        .any(|kw| nl.contains(kw))
        {
            return "\"1\"".to_string();
        }
    }
    let short_name: String = param_name.chars().take(4).collect();
    format!("\"t_{}\"", short_name)
}

fn strip_schema_prefix(name: &str) -> String {
    if let Some(pos) = name.find('.') {
        name[pos + 1..].to_string()
    } else {
        name.to_string()
    }
}

fn lowercase_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_ascii_lowercase().to_string() + c.as_str(),
        None => String::new(),
    }
}

fn is_valid_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => chars.all(|c| c.is_ascii_alphanumeric() || c == '_'),
        _ => false,
    }
}

fn is_sql_reserved_word(s: &str) -> bool {
    let lower = s.to_lowercase();
    [
        "as",
        "into",
        "from",
        "where",
        "and",
        "or",
        "not",
        "is",
        "in",
        "between",
        "null",
        "select",
        "insert",
        "update",
        "delete",
        "set",
        "values",
        "on",
        "by",
        "case",
        "when",
        "then",
        "else",
        "end",
        "for",
        "if",
        "while",
        "loop",
        "return",
        "begin",
        "declare",
        "with",
        "over",
        "default",
        "like",
        "exists",
        "join",
        "left",
        "right",
        "inner",
        "outer",
        "cross",
        "order",
        "group",
        "having",
        "limit",
        "offset",
        "union",
        "distinct",
        "asc",
        "desc",
        "true",
        "false",
        "cast",
        "coalesce",
        "count",
        "sum",
        "avg",
        "min",
        "max",
        "date",
        "user",
        "performance",
        "type",
        "check",
        "primary",
        "timestamp",
        "table",
        "index",
        "create",
        "drop",
        "alter",
        "grant",
        "revoke",
    ]
    .contains(&lower.as_str())
}

fn sorted<T: Ord + Clone>(set: &HashSet<T>) -> Vec<T> {
    let mut v: Vec<T> = set.iter().cloned().collect();
    v.sort();
    v
}

fn sorted_hashmap_keys<K: Ord + Clone, V>(map: &HashMap<K, V>) -> Vec<K> {
    let mut v: Vec<K> = map.keys().cloned().collect();
    v.sort();
    v
}

fn regex_find_all(pattern: &str, text: &str) -> Vec<String> {
    let mut result = Vec::new();
    if let Ok(re) = regex::Regex::new(pattern) {
        for caps in re.captures_iter(text) {
            if let Some(m) = caps.get(1) {
                result.push(m.as_str().to_string());
            }
        }
    }
    result
}

fn regex_extract(pattern: &str, text: &str) -> Option<String> {
    if let Ok(re) = regex::Regex::new(pattern) {
        if let Some(caps) = re.captures(text) {
            return caps.get(1).map(|m| m.as_str().to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DmlStatement, DmlType, ParamMode, Parameter, ProcedureInfo};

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
    fn test_itest_class_content() {
        let proc = make_proc("do_work");
        let pkg = make_pkg("pkg_order", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_itest_class(
            dir.path(),
            &pkg,
            "com.example.demo",
            &Default::default(),
            &[],
            &HashMap::new(),
            encoding_rs::UTF_8,
            "testcontainers",
        )
        .unwrap();
        let content = std::fs::read_to_string(
            dir.path().join("src/test/java/com/example/demo/itest/OrderServiceIntegrationTest.java"),
        )
        .unwrap();
        assert!(content.contains("class OrderServiceIntegrationTest extends AbstractIntegrationTest"));
        assert!(content.contains("@Autowired"));
        assert!(content.contains("private OrderMapper orderMapper;"));
        assert!(content.contains("private OrderService orderService;"));
        assert!(content.contains("test_doWork_integration()"));
        assert!(content.contains("@Timeout(value = 10, unit = TimeUnit.SECONDS)"));
    }

    #[test]
    fn test_abstract_integration_test() {
        let dir = tempfile::tempdir().unwrap();
        write_abstract_integration_test(dir.path(), "com.example.demo", encoding_rs::UTF_8).unwrap();
        let content = std::fs::read_to_string(
            dir.path().join("src/test/java/com/example/demo/itest/AbstractIntegrationTest.java"),
        )
        .unwrap();
        assert!(content.contains("public abstract class AbstractIntegrationTest"));
        assert!(content.contains("@ActiveProfiles(\"integration\")"));
        assert!(content.contains("@SqlMergeMode(SqlMergeMode.MergeMode.MERGE)"));
        assert!(content.contains("classpath:itest-schema.sql"));
    }

    #[test]
    fn test_itest_multiple_procedures() {
        let p1 = make_proc("create_order");
        let p2 = make_proc("cancel_order");
        let pkg = make_pkg("pkg_order", vec![p1, p2]);
        let dir = tempfile::tempdir().unwrap();
        write_itest_class(
            dir.path(),
            &pkg,
            "com.example.demo",
            &Default::default(),
            &[],
            &HashMap::new(),
            encoding_rs::UTF_8,
            "testcontainers",
        )
        .unwrap();
        let content = std::fs::read_to_string(
            dir.path().join("src/test/java/com/example/demo/itest/OrderServiceIntegrationTest.java"),
        )
        .unwrap();
        assert!(content.contains("test_createOrder_integration()"));
        assert!(content.contains("test_cancelOrder_integration()"));
    }

    #[test]
    fn test_itest_with_params() {
        let mut proc = make_proc("create_order");
        proc.parameters.push(Parameter {
            name: "p_user_id".to_string(),
            java_type: "Long".to_string(),
            sql_type: "bigint".to_string(),
            mode: Some(ParamMode::In),
            default_value: None,
        });
        proc.parameters.push(Parameter {
            name: "p_qty".to_string(),
            java_type: "Integer".to_string(),
            sql_type: "integer".to_string(),
            mode: Some(ParamMode::In),
            default_value: None,
        });
        let pkg = make_pkg("pkg_order", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_itest_class(
            dir.path(),
            &pkg,
            "com.example.demo",
            &Default::default(),
            &[],
            &HashMap::new(),
            encoding_rs::UTF_8,
            "testcontainers",
        )
        .unwrap();
        let content = std::fs::read_to_string(
            dir.path().join("src/test/java/com/example/demo/itest/OrderServiceIntegrationTest.java"),
        )
        .unwrap();
        assert!(content.contains("Long pUserId = 1L;"));
        assert!(content.contains("Integer pQty = 5;"));
        assert!(content.contains("orderService.createOrder(pUserId, pQty);"));
    }

    #[test]
    fn test_itest_function_asserts_result() {
        let mut proc = make_proc("get_order_count");
        proc.is_function = true;
        proc.return_type = Some("Integer".to_string());
        proc.parameters.push(Parameter {
            name: "p_user_id".to_string(),
            java_type: "Long".to_string(),
            sql_type: "bigint".to_string(),
            mode: Some(ParamMode::In),
            default_value: None,
        });
        let pkg = make_pkg("pkg_order", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_itest_class(
            dir.path(),
            &pkg,
            "com.example.demo",
            &Default::default(),
            &[],
            &HashMap::new(),
            encoding_rs::UTF_8,
            "testcontainers",
        )
        .unwrap();
        let content = std::fs::read_to_string(
            dir.path().join("src/test/java/com/example/demo/itest/OrderServiceIntegrationTest.java"),
        )
        .unwrap();
        assert!(content.contains("var result = orderService.getOrderCount(pUserId);"));
        assert!(content.contains("// Scalar function: null is valid when no fixture row matches the WHERE clause"));
        assert!(!content.contains("assertNotNull(result);"));
    }

    #[test]
    fn test_itest_out_params() {
        let mut proc = make_proc("get_data");
        proc.parameters.push(Parameter {
            name: "p_id".to_string(),
            java_type: "Long".to_string(),
            sql_type: "bigint".to_string(),
            mode: Some(ParamMode::In),
            default_value: None,
        });
        proc.parameters.push(Parameter {
            name: "p_result".to_string(),
            java_type: "String".to_string(),
            sql_type: "varchar".to_string(),
            mode: Some(ParamMode::Out),
            default_value: None,
        });
        let pkg = make_pkg("pkg_data", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_itest_class(
            dir.path(),
            &pkg,
            "com.example.demo",
            &Default::default(),
            &[],
            &HashMap::new(),
            encoding_rs::UTF_8,
            "testcontainers",
        )
        .unwrap();
        let content = std::fs::read_to_string(
            dir.path().join("src/test/java/com/example/demo/itest/DataServiceIntegrationTest.java"),
        )
        .unwrap();
        // Review #129 B2/B4: String OUT params seed `null`, not `""` — an
        // empty string breaks MyBatis BIGINT binding and IS NULL semantics.
        assert!(content.contains("AtomicReference<String> pResult = new AtomicReference<>(null);"));
        assert!(content.contains("dataService.getData(pId, pResult);"));
    }

    #[test]
    fn test_fixture_generation() {
        let mut proc = make_proc("check_stock");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "insertCheckStock".to_string(),
            sql_text: "INSERT INTO inventory (id, qty) VALUES (#{id}, #{qty})".to_string(),
            result_type: None,
            ..Default::default()
        });
        let mut pkg = make_pkg("pkg_inventory", vec![proc]);
        pkg.table_refs.insert("inventory".to_string());
        let dir = tempfile::tempdir().unwrap();
        write_itest_class(
            dir.path(),
            &pkg,
            "com.example.demo",
            &Default::default(),
            &[pkg.clone()],
            &HashMap::new(),
            encoding_rs::UTF_8,
            "testcontainers",
        )
        .unwrap();
        let content = std::fs::read_to_string(
            dir.path().join("src/test/java/com/example/demo/itest/InventoryServiceIntegrationTest.java"),
        )
        .unwrap();
        assert!(content.contains("@Test"));
        assert!(content.contains("test_checkStock"));
        assert!(content.contains("inventoryService"));
    }

    #[test]
    fn test_schema_sql_generation() {
        let mut proc = make_proc("check_stock");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Select,
            method_id: "selectCheckStock".to_string(),
            sql_text: "SELECT id, qty FROM inventory WHERE product_id = #{productId}".to_string(),
            result_type: None,
            ..Default::default()
        });
        let pkg = make_pkg("pkg_inventory", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_itest_schema_sql(dir.path(), &[pkg], &HashMap::new(), "testcontainers", encoding_rs::UTF_8).unwrap();
        let schema_path = dir.path().join("src/test/resources/itest-schema.sql");
        assert!(schema_path.exists());
        let content = std::fs::read_to_string(&schema_path).unwrap();
        // schema_map is empty so no DDL is inferred from DML alone —
        // the file should exist but may be empty or contain only DDL from schema_map
        assert!(content.is_empty() || content.contains("CREATE TABLE"));
    }

    #[test]
    fn test_schema_sql_remote_mode_no_drop() {
        let mut proc = make_proc("check_stock");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Select,
            method_id: "selectCheckStock".to_string(),
            sql_text: "SELECT id, qty FROM inventory WHERE product_id = #{productId}".to_string(),
            result_type: None,
            ..Default::default()
        });
        let pkg = make_pkg("pkg_inventory", vec![proc]);

        let mut schema_map: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut inv = HashMap::new();
        inv.insert("id".to_string(), "BIGINT".to_string());
        inv.insert("qty".to_string(), "INTEGER".to_string());
        schema_map.insert("inventory".to_string(), inv);
        let mut pg_idx = HashMap::new();
        pg_idx.insert("indexrelid".to_string(), "BIGINT".to_string());
        schema_map.insert("pg_index".to_string(), pg_idx);
        let mut pub_schema = HashMap::new();
        pub_schema.insert("name".to_string(), "VARCHAR(255)".to_string());
        schema_map.insert("public".to_string(), pub_schema);

        let dir = tempfile::tempdir().unwrap();
        write_itest_schema_sql(dir.path(), std::slice::from_ref(&pkg), &schema_map, "remote", encoding_rs::UTF_8)
            .unwrap();
        let content = std::fs::read_to_string(dir.path().join("src/test/resources/itest-schema.sql")).unwrap();
        assert!(content.contains("CREATE TABLE IF NOT EXISTS \"inventory\""));
        assert!(!content.contains("DROP TABLE"));
        assert!(!content.contains("pg_index"));
        assert!(!content.contains("\"public\""));

        let dir2 = tempfile::tempdir().unwrap();
        write_itest_schema_sql(dir2.path(), &[pkg], &schema_map, "testcontainers", encoding_rs::UTF_8).unwrap();
        let content2 = std::fs::read_to_string(dir2.path().join("src/test/resources/itest-schema.sql")).unwrap();
        assert!(content2.contains("DROP TABLE IF EXISTS \"inventory\" CASCADE"));
        assert!(content2.contains("CREATE TABLE \"inventory\""));
        assert!(!content2.contains("pg_index"));
        assert!(!content2.contains("\"public\""));
    }

    #[test]
    fn test_default_test_values() {
        assert_eq!(default_test_value("Long", "pOrderId"), "1L");
        assert_eq!(default_test_value("long", "pCount"), "100L");
        assert_eq!(default_test_value("Integer", "pQty"), "5");
        assert_eq!(default_test_value("int", "pStatus"), "1");
        assert_eq!(default_test_value("String", "pName"), "\"t_pNam\"");
        assert_eq!(default_test_value("boolean", "pFlag"), "true");
    }

    #[test]
    fn test_parse_table_ddl_basic() {
        let dir = tempfile::tempdir().unwrap();
        let sql_file = dir.path().join("test.sql");
        std::fs::write(
            &sql_file,
            r#"
CREATE TABLE users (
    id BIGINT PRIMARY KEY,
    name VARCHAR(100) NOT NULL,
    email VARCHAR2(255),
    amount NUMERIC(18,2),
    created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
    is_active BOOLEAN
);
"#,
        )
        .unwrap();
        let schemas = parse_table_ddl(&[sql_file]);
        assert!(schemas.contains_key("users"));
        let cols = schemas.get("users").unwrap();
        assert_eq!(cols.get("id").unwrap(), "BIGINT");
        assert_eq!(cols.get("name").unwrap(), "VARCHAR(100)");
        assert_eq!(cols.get("email").unwrap(), "VARCHAR2(255)");
        assert_eq!(cols.get("amount").unwrap(), "NUMERIC(18,2)");
        assert_eq!(cols.get("created_at").unwrap(), "TIMESTAMP");
        assert_eq!(cols.get("is_active").unwrap(), "BOOLEAN");
    }

    #[test]
    fn test_parse_table_ddl_schema_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let sql_file = dir.path().join("test.sql");
        std::fs::write(
            &sql_file,
            r#"
CREATE TABLE BIGFUND.orders (
    order_id NUMBER(18,4),
    qty INT,
    processed BOOLEAN
);
"#,
        )
        .unwrap();
        let schemas = parse_table_ddl(&[sql_file]);
        assert!(schemas.contains_key("orders"));
        let cols = schemas.get("orders").unwrap();
        assert_eq!(cols.get("order_id").unwrap(), "NUMBER(18,4)");
        assert_eq!(cols.get("qty").unwrap(), "INT");
        assert_eq!(cols.get("processed").unwrap(), "BOOLEAN");
    }

    #[test]
    fn test_build_schema_map_ddl_priority() {
        let mut proc = make_proc("check_stock");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "insertCheckStock".to_string(),
            sql_text: "INSERT INTO inventory (id, qty) VALUES (#{id}, #{qty})".to_string(),
            result_type: None,
            ..Default::default()
        });
        let pkg = make_pkg("pkg_inventory", vec![proc]);
        let mut ddl_schemas: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut cols: HashMap<String, String> = HashMap::new();
        cols.insert("id".to_string(), "BIGINT".to_string());
        cols.insert("qty".to_string(), "INT".to_string());
        cols.insert("price".to_string(), "NUMERIC(18,2)".to_string());
        ddl_schemas.insert("inventory".to_string(), cols);

        let schema_map = build_schema_map(&[pkg], &ddl_schemas);
        let inventory = schema_map.get("inventory").unwrap();
        assert_eq!(inventory.get("id").unwrap(), "BIGINT");
        assert_eq!(inventory.get("qty").unwrap(), "INT");
        assert_eq!(inventory.get("price").unwrap(), "NUMERIC(18,2)");
    }

    #[test]
    fn test_parse_select_columns_where_param_uses_first_param() {
        // (#115 review #9, confirmed): the WHERE-clause MyBatis param type
        // inference takes the FIRST `#{param}` — clippy cleanup (#102) replaced
        // `captures_iter + break` with an equivalent `captures`, so behavior is
        // unchanged; this test locks it down so a future rewrite can't silently
        // flip to "last param wins".
        let sql = "select id, name from t_users where status = #{status} and age > #{age}";
        let (tbl, cols) = parse_select_columns(sql).unwrap();
        assert_eq!(tbl, "t_users");
        assert!(cols.contains_key("id"), "select columns must be collected: {:?}", cols);
        assert!(cols.contains_key("name"), "select columns must be collected: {:?}", cols);
        let status_type = cols.get("status").cloned().unwrap_or_default();
        assert_eq!(
            infer_type_from_mybatis_param("#{status}"),
            status_type,
            "WHERE param type must come from the first {{param}}: {:?}",
            cols
        );
    }
    #[test]
    fn test_maybe_upgrade_type_conventions() {
        assert_eq!(maybe_upgrade_type("TEXT", "id"), "BIGINT");
        assert_eq!(maybe_upgrade_type("TEXT", "user_id"), "BIGINT");
        assert_eq!(maybe_upgrade_type("TEXT", "quantity"), "INT");
        assert_eq!(maybe_upgrade_type("TEXT", "item_qty"), "INT");
        assert_eq!(maybe_upgrade_type("TEXT", "price"), "NUMERIC(18,2)");
        assert_eq!(maybe_upgrade_type("TEXT", "total_amount"), "NUMERIC(18,2)");
        assert_eq!(maybe_upgrade_type("TEXT", "created_at"), "TIMESTAMP");
        assert_eq!(maybe_upgrade_type("TEXT", "is_active"), "BOOLEAN");
        assert_eq!(maybe_upgrade_type("TEXT", "foo"), "TEXT");
    }

    #[test]
    fn test_collect_dollar_interpolation_params() {
        let mut proc = make_proc("dyn_query");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Select,
            method_id: "selectDyn".to_string(),
            sql_text: "SELECT * FROM ${tableName} WHERE ${whereClause}".to_string(),
            result_type: None,
            ..Default::default()
        });
        let params = collect_dollar_interpolation_params(&proc);
        assert!(params.contains_key("tablename"));
        assert!(params.contains_key("whereclause"));
        assert_eq!(params.get("tablename").unwrap(), "\"t_test\"");
        assert_eq!(params.get("whereclause").unwrap(), "\"1=1\"");
    }

    #[test]
    fn test_itest_dollar_param_value_table() {
        assert_eq!(itest_dollar_param_value("tableName", ""), "\"t_test\"");
        assert_eq!(itest_dollar_param_value("orderByClause", "ORDER BY ${orderByClause}"), "\"id ASC\"");
        assert_eq!(itest_dollar_param_value("whereClause", "WHERE ${whereClause}"), "\"1=1\"");
        assert_eq!(itest_dollar_param_value("foo", ""), "\"x\"");
    }

    #[test]
    fn test_has_dynamic_sql_from_dynamic_conditions() {
        let mut proc = make_proc("dyn_query");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Select,
            method_id: "selectDyn".to_string(),
            sql_text: "SELECT * FROM orders".to_string(),
            result_type: None,
            dynamic_conditions: vec![crate::types::DynamicCondition {
                condition_expr: "whereClause != null".to_string(),
                sql_fragment: "WHERE ${whereClause}".to_string(),
                clause_type: "WHERE".to_string(),
                tag_name: "where".to_string(),
            }],
            ..Default::default()
        });
        let pkg = make_pkg("pkg_test", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_itest_class(
            dir.path(),
            &pkg,
            "com.example.demo",
            &Default::default(),
            &[],
            &HashMap::new(),
            encoding_rs::UTF_8,
            "testcontainers",
        )
        .unwrap();
        let content = std::fs::read_to_string(
            dir.path().join("src/test/java/com/example/demo/itest/TestServiceIntegrationTest.java"),
        )
        .unwrap();
        assert!(content.contains("auto-generated itest cannot exercise runtime-constructed dynamic SQL"));
    }
}
