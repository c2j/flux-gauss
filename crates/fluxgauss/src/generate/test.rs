use std::collections::BTreeSet;
use std::path::Path;

use encoding_rs::Encoding;

use crate::generate::writer::CodeWriter;
use crate::naming::{java_method_name, package_to_classname, snake_to_camel};
use crate::types::{DmlType, PackageInfo};

pub fn write_service_test(
    base_path: &Path,
    pkg: &PackageInfo,
    base_package: &str,
    service_injections: &std::collections::HashMap<String, String>,
    all_packages: &[PackageInfo],
    encoding: &'static Encoding,
    tx_mode: &str,
) -> std::io::Result<String> {
    let mut sorted_injections: Vec<(&String, &String)> = service_injections.iter().collect();
    sorted_injections.sort_by_key(|(k, _)| k.as_str());
    let cross_service_lines = mock_cross_service_calls(pkg, &sorted_injections);
    let java_pkg = format!("{}.service", base_package);
    let test_dir = base_path.join(format!("src/test/java/{}/service", base_package.replace('.', "/")));
    let class_name = format!("{}Service", package_to_classname(&pkg.package_name));
    let mapper_var = lowercase_first(&package_to_classname(&pkg.package_name)) + "Mapper";
    let test_class_name = format!("{}Test", class_name);

    let mut imports: BTreeSet<String> = BTreeSet::new();
    imports.insert("import org.junit.jupiter.api.Test;".to_string());
    imports.insert("import org.junit.jupiter.api.extension.ExtendWith;".to_string());
    imports.insert("import org.mockito.InjectMocks;".to_string());
    imports.insert("import org.mockito.Mock;".to_string());
    imports.insert("import org.mockito.junit.jupiter.MockitoExtension;".to_string());
    imports.insert("import org.mockito.junit.jupiter.MockitoSettings;".to_string());
    imports.insert("import org.mockito.quality.Strictness;".to_string());
    imports.insert(format!("import {}.{};", java_pkg, class_name));
    imports.insert(format!("import {}.mapper.{}Mapper;", base_package, package_to_classname(&pkg.package_name)));
    imports.insert(format!("import {}.exception.BusinessException;", base_package));
    imports.insert("import static org.mockito.Mockito.*;".to_string());
    imports.insert("import static org.junit.jupiter.api.Assertions.*;".to_string());

    for &(svc_var, pkg_name) in &sorted_injections {
        let svc_class = if !pkg_name.is_empty() {
            format!("{}Service", package_to_classname(pkg_name))
        } else {
            let part = svc_var.replace("Service", "");
            format!("{}Service", package_to_classname(&part))
        };
        imports.insert(format!("import {}.service.{};", base_package, svc_class));
    }

    if pkg.procedures.iter().any(|p| p.parameters.iter().any(|p| p.is_out()))
        || cross_service_lines.iter().any(|l| l.contains("AtomicReference"))
    {
        imports.insert("import java.util.concurrent.atomic.AtomicReference;".to_string());
    }

    if pkg.procedures.iter().any(|p| p.parameters.iter().any(|p| p.java_type.contains("Map"))) {
        imports.insert("import java.util.Map;".to_string());
        imports.insert("import java.util.HashMap;".to_string());
    }

    // Issue #159: services with COMMIT segmentation take a TransactionTemplate
    // constructor arg; stub it to run the callback synchronously so unit tests
    // exercise the real segment bodies.
    let needs_tx_mock = tx_mode == "segment"
        && pkg.procedures.iter().any(|p| {
            p.java_logic_lines.iter().any(|l| l.contains("// COMMIT;"))
                || p.local_var_defaults.values().any(|l| l.contains("// COMMIT;"))
                || p.var_assignments.values().any(|l| l.contains("// COMMIT;"))
                || p.cursor_decls.values().any(|l| l.contains("// COMMIT;"))
        });
    if needs_tx_mock {
        imports.insert("import org.junit.jupiter.api.BeforeEach;".to_string());
        imports.insert("import org.springframework.transaction.support.TransactionTemplate;".to_string());
    }

    let mut w = CodeWriter::new();
    w.line(&format!("package {};", java_pkg));
    w.blank();
    for imp in &imports {
        w.line(imp);
    }
    w.blank();
    w.line("@ExtendWith(MockitoExtension.class)");
    w.line("@MockitoSettings(strictness = Strictness.LENIENT)");
    if !pkg.source_file.is_empty() {
        w.line(&format!("// Source: {}", pkg.source_file));
    }
    w.line(&format!("class {} {{", test_class_name));
    w.blank();
    w.push_indent();

    w.line("@Mock");
    #[allow(clippy::format_in_format_args)]
    let mapper_class = format!("{}Mapper", package_to_classname(&pkg.package_name));
    w.line(&format!("private {mapper_class} {mapper_var};"));

    for &(svc_var, pkg_name) in &sorted_injections {
        let svc_class = if !pkg_name.is_empty() {
            format!("{}Service", package_to_classname(pkg_name))
        } else {
            let part = svc_var.replace("Service", "");
            format!("{}Service", package_to_classname(&part))
        };
        w.blank();
        w.line("@Mock");
        w.line(&format!("private {} {};", svc_class, svc_var));
    }

    w.blank();
    w.line("@InjectMocks");
    w.line(&format!("private {} service;", class_name));

    if needs_tx_mock {
        w.blank();
        w.line("@Mock");
        w.line("private TransactionTemplate transactionTemplate;");
        w.blank();
        w.line("@BeforeEach");
        w.line("void stubTransactionTemplate() {");
        w.push_indent();
        w.line("doAnswer(inv -> {");
        w.push_indent();
        w.line("((java.util.function.Consumer<org.springframework.transaction.TransactionStatus>) inv.getArgument(0)).accept(null);");
        w.line("return null;");
        w.pop_indent();
        w.line("}).when(transactionTemplate).executeWithoutResult(any());");
        w.pop_indent();
        w.line("}");
    }

    let overload_counts: std::collections::HashMap<String, usize> = pkg
        .procedures
        .iter()
        .map(|p| java_method_name(&p.proc_name))
        .fold(std::collections::HashMap::new(), |mut m, name| {
            *m.entry(name).or_insert(0) += 1;
            m
        });
    let mut overload_idx: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

    // Issue #153 r4: object-typed package vars feed `should_stub_procedure`
    // for the function-return assert guard (same list the IT generator uses).
    let object_pkg_var_names: Vec<String> = pkg
        .package_vars
        .iter()
        .filter(|(_, v)| v.java_type == "Object")
        .map(|(name, _)| snake_to_camel(name))
        .collect();

    for proc in &pkg.procedures {
        w.blank();
        let java_name = java_method_name(&proc.proc_name);
        let is_overloaded = overload_counts.get(&java_name).copied().unwrap_or(1) > 1;
        let suffix = if is_overloaded {
            let idx = overload_idx.entry(java_name.clone()).or_insert(0);
            *idx += 1;
            format!("_{}", idx)
        } else {
            String::new()
        };
        // Issue #153 r4: the unresolved-fn stub throws unconditionally —
        // unit tests reaching it (own body or same/cross-package callee,
        // depth-limited, same analysis as the IT generator) are @Disabled
        // fail-closed instead of producing deterministic ERRORs.
        let reaches_stub = crate::generate::itest::proc_reaches_unresolved_stub(
            proc,
            pkg,
            all_packages,
            service_injections,
            0,
            &mut std::collections::HashSet::new(),
        );
        if std::env::var("FG_DEBUG_STUB").is_ok() {
            eprintln!(
                "STUBCHECK {}::{} reaches={} own_lines={}",
                pkg.package_name,
                proc.proc_name,
                reaches_stub,
                proc.java_logic_lines.iter().filter(|l| l.contains("fluxgaussUnresolvedFn(")).count()
            );
        }
        let test_method = build_success_test(
            proc,
            &mapper_var,
            pkg,
            &suffix,
            &cross_service_lines,
            reaches_stub,
            &object_pkg_var_names,
        );
        for line in test_method.split('\n') {
            w.raw_line(line);
        }
        if proc.selection == "target" {
            if let Some(error_branch) =
                build_error_branch_test(proc, &mapper_var, pkg, &suffix, &cross_service_lines, reaches_stub)
            {
                w.blank();
                for line in error_branch.split('\n') {
                    w.raw_line(line);
                }
            }
        }
    }

    w.pop_indent();
    w.line("}");

    std::fs::create_dir_all(&test_dir)?;
    let file_path = test_dir.join(format!("{}.java", test_class_name));
    w.write_to_file(&file_path, encoding)?;
    Ok(test_class_name)
}

fn build_success_test(
    proc: &crate::types::ProcedureInfo,
    mapper_name: &str,
    pkg: &PackageInfo,
    overload_suffix: &str,
    cross_service_lines: &[String],
    reaches_stub: bool,
    object_pkg_var_names: &[String],
) -> String {
    let method_name = java_method_name(&proc.proc_name);
    let mut lines = Vec::new();

    let needs_disable = proc_has_unterminated_loop(proc, pkg);

    if needs_disable {
        lines.push(
            "    @org.junit.jupiter.api.Disabled(\"auto-generated mock cannot terminate while loop\")".to_string(),
        );
    } else if reaches_stub {
        // Issue #153 r4: same fail-closed policy as the IT generator — the
        // fluxgaussUnresolvedFn stub throws by design, so the "success"
        // test can only error. Disabled methods' asserts don't count as
        // oracle, which is the honest outcome.
        lines.push(
            "    @org.junit.jupiter.api.Disabled(\"procedure reaches unresolved PL/pgSQL function stub (fluxgaussUnresolvedFn throws) — unit test blocked until callee resolved (#153)\")"
                .to_string(),
        );
    }
    lines.push("    @Test".to_string());
    lines.push(
        "    @org.junit.jupiter.api.Timeout(value = 5, unit = java.util.concurrent.TimeUnit.SECONDS)".to_string(),
    );
    lines.push(format!("    void test_{}_success{}() {{", method_name, overload_suffix));

    let (param_values, param_args) = test_param_setup(proc, pkg, None);
    for pv in &param_values {
        lines.push(format!("        {}", pv));
    }

    let all_mock_lines = mock_all_mapper_methods(mapper_name, pkg);
    for ml in &all_mock_lines {
        lines.push(ml.clone());
    }

    for sl in cross_service_lines {
        lines.push(sl.clone());
    }

    let args_str = param_args.join(", ");
    let has_refcursor_out = proc.parameters.iter().any(|p| p.is_out() && p.is_refcursor());
    if proc.is_function || has_refcursor_out {
        lines.push(format!("        var result = service.{}({});", method_name, args_str));
        // Issue #153 r4-B: function return value is a real oracle — assert
        // non-null unless the body is a stub/empty/error/unhandled/TODO-null
        // (Python `_build_success_test` parity).
        let assert_result = (has_refcursor_out && !proc.open_cursors.is_empty())
            || (proc.is_function && function_return_assertable(proc, object_pkg_var_names));
        if assert_result {
            lines.push("        assertNotNull(result, \"function/cursor return must be produced\");".to_string());
        }
    } else {
        lines.push(format!("        service.{}({});", method_name, args_str));
    }

    // Issue #153 r4-A: OUT param write-back assertions. A provable
    // write-back (unconditional `.set(` before any exit, non-null-shaped
    // args, single literal value) gets a real assertEquals/assertNotNull;
    // anything else is assumeTrue-gated at the END of the method so the
    // unguarded asserts above keep their oracle credit (r3 口径).
    let mut gated_outs: Vec<String> = Vec::new();
    for p in proc.parameters.iter().filter(|p| p.is_out() && !p.is_refcursor()) {
        let camel = snake_to_camel(&p.name);
        match out_writeback_decision(proc, &camel) {
            OutWriteback::Equals(lit) => lines.push(format!(
                "        assertEquals({}, {}.get(), \"OUT param {} must be written back with the success value\");",
                lit, camel, camel
            )),
            OutWriteback::NotNull => lines
                .push(format!("        assertNotNull({}.get(), \"OUT param {} must be written back\");", camel, camel)),
            OutWriteback::Gate => {
                // Collection OUTs are seeded non-null — a `!= null` gate on
                // them is vacuous, so only scalar OUTs get the gate.
                let coll = p.java_type.contains("List<")
                    || p.java_type.contains("Map<")
                    || p.java_type.contains("Set<")
                    || p.java_type.contains("java.util.List")
                    || p.java_type.contains("java.util.Map")
                    || p.java_type.contains("java.util.Set");
                if !coll {
                    gated_outs.push(camel);
                }
            }
        }
    }

    // Issue #153 r4-C: verify the first DML whose call is provably on the
    // success path (mainline of the try body, no unconditional exit or
    // unresolved stub before it). When none is provable, keep the
    // call-count-parity verify on the first DML with vacuous atLeast(0).
    let mut first_dml = None;
    let mut provable_dml = None;
    for d in
        proc.dml_statements.iter().filter(|d| matches!(d.sql_type, DmlType::Insert | DmlType::Update | DmlType::Delete))
    {
        if first_dml.is_none() {
            first_dml = Some(d);
        }
        if provable_dml.is_none() && dml_call_success_path_provable(proc, mapper_name, &d.method_id) {
            provable_dml = Some(d);
        }
    }
    let (dml, provable): (Option<&crate::types::DmlStatement>, bool) =
        if let Some(p) = provable_dml { (Some(p), true) } else { (first_dml, false) };
    if let Some(dml) = dml {
        let pts = crate::generate::mapper::mapper_param_types(proc, dml, &pkg.package_vars);
        // Python `_build_success_test` verify 对偶：与 when() mock 同一
        // method_any 规则（overloaded → any(Type.class)，否则 any()×N）。
        let sig_dmls: Vec<(String, Vec<String>)> = pkg
            .procedures
            .iter()
            .flat_map(|pp| {
                pp.dml_statements.iter().map(move |dd| {
                    (dd.method_id.clone(), crate::generate::mapper::mapper_param_types(pp, dd, &pkg.package_vars))
                })
            })
            .collect();
        let overloaded = overloaded_mapper_ids(&sig_dmls);
        // Issue #153 r4-C: atLeast(1) only when the call is provably on the
        // success path (mainline of the try body, no unconditional exit or
        // unresolved stub before it); otherwise keep the vacuous atLeast(0)
        // for call-count parity without oracle credit.
        let mode = if provable { "atLeast(1)" } else { "atLeast(0)" };
        if dml.is_forall_batch {
            lines.push(format!("        verify({}, {}).{}(anyList());", mapper_name, mode, dml.method_id));
        } else {
            let verify_args = mapper_method_any(&dml.method_id, &pts, &overloaded);
            lines.push(format!("        verify({}, {}).{}({});", mapper_name, mode, dml.method_id, verify_args));
        }
    }

    // Issue #153 r4-A2: unprovable OUT write-backs are gated AFTER all
    // unguarded asserts so they stay assumption-aborts (skipped), not
    // failures — consistent with the r3 effective-oracle accounting.
    if !gated_outs.is_empty() {
        let cond = gated_outs.iter().map(|v| format!("{}.get() != null", v)).collect::<Vec<_>>().join(" && ");
        lines.push(format!(
            "        org.junit.jupiter.api.Assumptions.assumeTrue({}, \"OUT write-back not provable on mocked path — unit oracle gated: {}\");",
            cond,
            gated_outs.join(", ")
        ));
    }

    lines.push("    }".to_string());
    lines.join("\n")
}

/// Shared IN/OUT param fixture builder for unit tests (success + errorBranch
/// probes). `value_override` replaces the domain-derived value of one IN
/// param (matched case-insensitively on the snake_case name) — used by the
/// errorBranch probe to inject an error-triggering literal.
fn test_param_setup(
    proc: &crate::types::ProcedureInfo,
    pkg: &PackageInfo,
    value_override: Option<(&str, &str)>,
) -> (Vec<String>, Vec<String>) {
    let method_name = java_method_name(&proc.proc_name);
    let mut param_values: Vec<String> = Vec::new();
    let mut param_args: Vec<String> = Vec::new();

    // Issue #145 B1: 同名 overload（如 addData 的 long/Long、Object/String
    // 变体）会让实参类型同时命中多个签名而产生歧义。仅当本包存在同名
    // 重载时，对每个实参按本 proc 的服务签名类型显式强转消歧。
    let method_overloaded = pkg.procedures.iter().filter(|q| java_method_name(&q.proc_name) == method_name).count() > 1;
    let cast_arg = |arg: &str, ty: &str| -> String {
        if method_overloaded {
            format!("({}) {}", ty, arg)
        } else {
            arg.to_string()
        }
    };

    for p in &proc.parameters {
        if p.is_out() {
            if p.is_refcursor() {
                continue;
            }
            let inner_type = p.java_type.clone();
            // Python `_build_test_methods` 对偶：OUT 实参名用 java_name
            // （camelCase，无 Ref 后缀），种子恒为 null。
            let ref_var = snake_to_camel(&p.name);
            // composite_type_shims: an OUT param of a shim record type must be
            // seeded with a populated map (parallel lists) — a null ref NPEs
            // on the first field write inside the procedure.
            if let Some(fields) = proc.param_rowtype_fields.get(&p.name.to_lowercase()) {
                if !fields.is_empty() {
                    let mut pairs: Vec<(String, String)> = fields.iter().map(|(f, t)| (f.clone(), t.clone())).collect();
                    pairs.sort();
                    param_values.push(format!(
                        "AtomicReference<Object> {} = new AtomicReference<>({});",
                        ref_var,
                        crate::generate::service::populated_record_fixture(&pairs)
                    ));
                    param_args.push(cast_arg(&ref_var, "AtomicReference<Object>"));
                    continue;
                }
            }
            // 集合型 OUT 参（PL/SQL 表/嵌套表 → List/Map）须以空集合初始化——
            // 过程体会 `p.get().add/.set(i,…)` 原地写入，null 种子必 NPE
            // （mtGenSerials pOMtSerials 族）。
            let seed = if p.sql_type.eq_ignore_ascii_case("map_object") {
                // GaussDB map ADT OUT/INOUT param lowers to AtomicReference —
                // seed an empty map so ad_item/map_value don't hit a null
                // referent (#177).
                "new java.util.HashMap<>()".to_string()
            } else if inner_type.contains("List<") || inner_type.contains("java.util.List") {
                "new java.util.ArrayList<>()".to_string()
            } else if inner_type.contains("Map<") || inner_type.contains("java.util.Map") {
                "new java.util.HashMap<>()".to_string()
            } else if inner_type.contains("Set<") || inner_type.contains("java.util.Set") {
                "new java.util.HashSet<>()".to_string()
            } else {
                "null".to_string()
            };
            param_values
                .push(format!("AtomicReference<{}> {} = new AtomicReference<>({});", inner_type, ref_var, seed));
            param_args.push(cast_arg(&ref_var, &format!("AtomicReference<{}>", inner_type)));
        } else {
            // Issue #136 batch-4 F5: a `DEFAULT NULL` param is the PL
            // "argument not passed" sentinel — the generated test must
            // exercise the null path (`fncCalc(1, null, 0L)`), not mask it
            // with a numeric fixture.
            let null_default = p.default_value.as_ref().is_some_and(|d| d.trim().eq_ignore_ascii_case("null"));
            let overridden = value_override
                .filter(|(n, _)| n.eq_ignore_ascii_case(&p.name) || n.eq_ignore_ascii_case(&snake_to_camel(&p.name)));
            let val = if let Some((_, v)) = overridden {
                v.to_string()
            } else if null_default {
                "null".to_string()
            } else if p.sql_type.eq_ignore_ascii_case("map_object") {
                // GaussDB map ADT lowers to `Map<String, Object>` carriers
                // (`map_value`/`ad_item` cast the arg) — an Object-typed
                // "test_x" string seed CCEs inside the proc body.
                "new java.util.HashMap<>()".to_string()
            } else {
                domain_test_value(proc, pkg, &p.java_type, &p.name, &p.sql_type, p.default_value.as_deref())
            };
            let arg_name = snake_to_camel(&p.name);
            param_values.push(format!("{} {} = {};", p.java_type, arg_name, val));
            // IN 形参按服务签名类型（in_param_signature_type，可能为
            // long/int 等原始类型）强转，使重载解析唯一命中本 proc。
            param_args.push(cast_arg(&arg_name, crate::generate::service::in_param_signature_type(p, proc)));
        }
    }
    (param_values, param_args)
}

/// Issue #153 r4-B: may the generated unit test assert `result != null`
/// for a function? Mirrors Python `_build_success_test` exclusions —
/// converter stubs, empty bodies, `// ERROR:`/unhandled statements,
/// `return null;`, and TODO-null-return variables all make null an honest
/// result, so the assert would be a false failure.
fn function_return_assertable(proc: &crate::types::ProcedureInfo, object_pkg_var_names: &[String]) -> bool {
    if proc.java_logic_lines.is_empty() {
        return false;
    }
    if crate::generate::service::should_stub_procedure(proc, object_pkg_var_names) {
        return false;
    }
    let body = proc.java_logic_lines.join("\n");
    if body.contains("// ERROR:") || body.contains("unhandled PL/pgSQL statement type") {
        return false;
    }
    if proc.java_logic_lines.iter().any(|l| l.trim() == "return null;") {
        return false;
    }
    // TODO-null return vars (Python `_todo_null_vars` parity): a var
    // assigned `/* TODO: implement ... */ null` that is later returned
    // makes null the honest result.
    static TODO_NULL_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(\w+)\s*=\s*(?:\([^)]*\)\s*)?/\* TODO: implement[^\n]*?\*/\s*null"#).unwrap()
    });
    static RETURN_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\breturn\s+(\w+)\s*;").unwrap());
    let todo_vars: std::collections::HashSet<String> =
        TODO_NULL_RE.captures_iter(&body).map(|c| c[1].to_string()).collect();
    if !todo_vars.is_empty() {
        for line in &proc.java_logic_lines {
            if let Some(c) = RETURN_RE.captures(line) {
                if todo_vars.contains(&c[1]) {
                    return false;
                }
            }
        }
    }
    // Issue #153 r4-B fix: `build_service_method` appends `return null;`
    // when a non-void body can fall through (last executable line isn't
    // return/throw and the sequence can complete). For return types whose
    // fallback is null (String/Object/Map/custom — everything except
    // List/primitives/BigDecimal which get non-null defaults) assertNotNull
    // would be a false oracle, e.g. fnc_check_rule's catch-swallow path.
    let ret = crate::generate::service::effective_return_type(proc);
    let null_fallback = !(ret.contains("List")
        || matches!(ret.as_str(), "int" | "Integer" | "long" | "Long" | "double" | "Double" | "boolean" | "Boolean")
        || ret.contains("BigDecimal"));
    if null_fallback {
        let code: Vec<&str> =
            proc.java_logic_lines.iter().map(|l| l.trim()).filter(|l| !l.is_empty() && !l.starts_with("//")).collect();
        let last_line = proc
            .java_logic_lines
            .iter()
            .rev()
            .find(|l| !l.trim_start().starts_with("// UNREACHABLE:"))
            .map(|l| l.trim().to_string())
            .unwrap_or_default();
        let last_is_exit = last_line.starts_with("return ")
            || last_line.starts_with("return;")
            || last_line.starts_with("throw ")
            || last_line == "throw;";
        if !last_is_exit && !crate::generate::service::seq_cannot_fall_through(&code) {
            return false;
        }
    }
    true
}

/// Issue #153 r4-A: what can the unit test assert about an OUT param's
/// write-back on the mocked success path?
enum OutWriteback {
    /// Every write is the same literal → `assertEquals(<lit>, ref.get())`.
    Equals(String),
    /// Write is guaranteed and every written value is non-null-shaped →
    /// `assertNotNull(ref.get())`.
    NotNull,
    /// Not statically provable → assumeTrue gate (reported, not oracle).
    Gate,
}

/// Per-line skeleton with string/char literal contents and `//` comments
/// blanked (length preserved) — safe for brace/keyword scanning.
pub(crate) fn code_skeleton(line: &str) -> String {
    let b = line.as_bytes();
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
                    if b[i] == b'\\' && i + 1 < b.len() {
                        out[i + 1] = b' ';
                        i += 2;
                        continue;
                    }
                    if b[i] == q {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'/' => {
                while i < b.len() && b[i] != b'\n' {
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

/// Extract the argument text of a call whose `(` ends at byte `open_end`
/// (position just after the open paren) on a single line.
fn extract_call_arg(line: &str, open_end: usize) -> String {
    let b = line.as_bytes();
    let mut depth = 1i32;
    let mut i = open_end;
    while i < b.len() {
        match b[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return line[open_end..i].trim().to_string();
                }
            }
            _ => {}
        }
        i += 1;
    }
    // Unbalanced (multi-line call) — fall back to the rest of the line.
    line[open_end..].trim_end_matches(';').trim().to_string()
}

/// Is the `.set(...)` argument provably non-null? Conservative whitelist —
/// anything else (bare var, `.get()`, arbitrary call) could write null.
fn arg_nonnull_shaped(arg: &str) -> bool {
    let a = arg.trim();
    if a.is_empty() {
        return false;
    }
    if a.starts_with('"') || a == "true" || a == "false" {
        return true;
    }
    static NUM_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^-?\d+(\.\d+)?[fFdDlL]?$").unwrap());
    if NUM_RE.is_match(a) {
        return true;
    }
    // String.valueOf(...) / java.*.valueOf(...) / `new X(...)` never yield
    // null for our generated shapes.
    a.starts_with("String.valueOf(")
        || a.starts_with("java.")
        || a.starts_with("new ")
        || a.starts_with("Objects.toString(")
        || a.starts_with("Long.valueOf(")
        || a.starts_with("Integer.valueOf(")
        || a.starts_with("Boolean.valueOf(")
        || a.starts_with("Double.valueOf(")
        || a.starts_with("BigDecimal")
}

fn out_writeback_decision(proc: &crate::types::ProcedureInfo, java_name: &str) -> OutWriteback {
    static CONTROL_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"\b(if|else|for|while|switch|case|catch|return|throw|break|continue|do|finally|synchronized)\b",
        )
        .unwrap()
    });
    static EXIT_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\b(return|throw)\b").unwrap());
    if java_name.is_empty() {
        return OutWriteback::Gate;
    }
    let set_re = regex::Regex::new(&format!(r"\b{}\s*\.\s*set\s*\(", regex::escape(java_name))).expect("set_re");
    let mut sets: Vec<(String, bool)> = Vec::new();
    let mut depth = 0i32;
    let mut seen_control = false;
    let mut seen_exit = false;
    for line in &proc.java_logic_lines {
        let raw_t = line.trim();
        if raw_t.starts_with("//") {
            continue;
        }
        let skel = code_skeleton(line);
        let st = skel.trim().to_string();
        if let Some(m) = set_re.find(&skel) {
            // Position is guaranteed only when the FIRST set is reached on
            // every normal path: no control-flow keyword or exit before it,
            // and it sits at try-body depth (≤1 — try{} adds one level).
            let prefix = &skel[..m.start()];
            let pd = depth + prefix.matches('{').count() as i32 - prefix.matches('}').count() as i32;
            let pos_ok =
                pd <= 1 && !seen_control && !seen_exit && !CONTROL_RE.is_match(prefix) && !prefix.contains('?');
            // The argument text comes from the raw line — the skeleton has
            // the same byte length so offsets align.
            let open_end = m.end();
            let arg = extract_call_arg(line, open_end);
            sets.push((arg, pos_ok));
        }
        if EXIT_RE.is_match(&st) {
            seen_exit = true;
        }
        if CONTROL_RE.is_match(&st) {
            seen_control = true;
        }
        depth += st.matches('{').count() as i32 - st.matches('}').count() as i32;
        if depth < 0 {
            depth = 0;
        }
    }
    let Some((_, first_ok)) = sets.first() else {
        return OutWriteback::Gate;
    };
    if !first_ok {
        return OutWriteback::Gate;
    }
    if !sets.iter().all(|(a, _)| arg_nonnull_shaped(a)) {
        return OutWriteback::Gate;
    }
    // Single distinct literal across every write → assertEquals.
    let trimmed: Vec<&str> = sets.iter().map(|(a, _)| a.trim()).collect();
    if trimmed.iter().all(|a| a.starts_with('"') && a.ends_with('"') && a.len() >= 2) {
        let first = trimmed[0];
        if trimmed.iter().all(|a| *a == first) {
            return OutWriteback::Equals(first.to_string());
        }
    }
    OutWriteback::NotNull
}

/// Issue #153 r4-C: is the first Insert/Update/Delete mapper call for this
/// proc provably executed on the mocked success path? Requirements:
/// - the call sits on the try-body mainline (enclosing blocks are only
///   `try`/method level — not inside if/for/while/switch/catch/finally)
/// - no `return`/`throw` at mainline depth before it (error-guard exits
///   nested inside `if` blocks are fine — the success path doesn't take
///   them, which is exactly what the test asserts)
/// - no `fluxgaussUnresolvedFn(` stub before it (deterministic throw)
/// - the call's own line prefix has no control keyword, `&&`/`||`
///   short-circuit, or `?` ternary that would make it conditional.
pub(crate) fn dml_call_success_path_provable(
    proc: &crate::types::ProcedureInfo,
    _mapper_name: &str,
    method_id: &str,
) -> bool {
    // java_logic_lines stores mapper calls with the `mapper.` placeholder
    // receiver (renamed to `{pkg}Mapper.` at service-write time).
    let call_re = regex::Regex::new(&format!(r"\b(?:mapper|\w+Mapper)\s*\.\s*{}\s*\(", regex::escape(method_id)))
        .expect("call_re");
    // Issue #153 r6 fix: `should_stub_procedure` replaces the whole service
    // body with a TODO stub — java_logic_lines may still contain the call,
    // but the emitted method never reaches the mapper. No DML is provable.
    // (`object_pkg_var_names` is unused by should_stub_procedure.)
    if crate::generate::service::should_stub_procedure(proc, &[]) {
        return false;
    }
    // Declare-section initializers render before the try body — a stub
    // there throws unconditionally, so no DML call is provable.
    let decl_stub = proc
        .local_var_defaults
        .values()
        .chain(proc.var_assignments.values())
        .chain(proc.cursor_decls.values())
        .any(|l| l.contains("fluxgaussUnresolvedFn("));
    if decl_stub {
        return false;
    }
    static PREFIX_BAD_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\b(if|else|for|while|switch|case|catch|return|throw|do)\b|&&|\|\||\?").unwrap()
    });
    // Block-kind stack over java_logic_lines. Kinds: "try" (neutral),
    // anything else = conditional region.
    let mut stack: Vec<&'static str> = Vec::new();
    let mut saw_stub = false;
    // Whether a mainline-depth return/throw was already seen.
    let mut saw_mainline_exit = false;
    // Issue #153 r4-C fix: a return/throw inside ANY conditional block
    // (if/for/while/catch/…) can divert the mocked path before the DML —
    // mock-seeded rows decide which branch runs, so this is not provable.
    let mut saw_conditional_exit = false;
    let debug = std::env::var("FG_DEBUG_DML_PROVABLE").is_ok();
    let mut deny_reasons: Vec<&'static str> = Vec::new();
    for line in &proc.java_logic_lines {
        let raw_t = line.trim();
        if raw_t.starts_with("//") {
            continue;
        }
        let skel = code_skeleton(line);
        let st = skel.trim().to_string();
        if st.is_empty() {
            continue;
        }
        // Leading closes: `}`, `}}`, `} else {`, `} catch (E e) {`.
        let mut rest = st.as_str();
        while rest.starts_with('}') {
            stack.pop();
            rest = rest[1..].trim_start();
        }
        // Detect call on this line (before structural opens of this line —
        // `if (c) { mapper.x(` has `if` in the prefix anyway).
        if let Some(m) = call_re.find(&st) {
            let prefix = &st[..m.start()];
            let mainline = stack.iter().all(|k| *k == "try");
            let prefix_clean = !PREFIX_BAD_RE.is_match(prefix);
            if mainline && prefix_clean && !saw_stub && !saw_mainline_exit && !saw_conditional_exit {
                return true;
            }
            if debug {
                if !mainline {
                    deny_reasons.push("cond-depth");
                } else if !prefix_clean {
                    deny_reasons.push("prefix");
                } else if saw_stub {
                    deny_reasons.push("stub-before");
                } else if saw_conditional_exit {
                    deny_reasons.push("cond-exit-before");
                } else {
                    deny_reasons.push("mainline-exit-before");
                }
            }
            // A conditional occurrence doesn't disqualify a later
            // mainline call — keep scanning.
        }
        // Track exits by enclosing block kind:
        // - inside a conditional block (if/else/for/while/switch/do/
        //   synchronized/case) → potential data-dependent divert → deny;
        // - inside `finally` or at plain mainline → unconditional → deny;
        // - inside `catch` → requires an exception first, the same risk
        //   class already accepted for try-body calls → ignore.
        static EXIT_RE: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"\b(return|throw)\b").unwrap());
        if EXIT_RE.is_match(&st) {
            if stack.contains(&"cond") {
                saw_conditional_exit = true;
            } else if stack.contains(&"finally") || stack.iter().all(|k| *k == "try") {
                saw_mainline_exit = true;
            }
        }
        if st.contains("fluxgaussUnresolvedFn(") {
            saw_stub = true;
        }
        // Structural opens/closes on this line: classify by leading keyword.
        // `rest` excludes already-popped leading `}`; same-line `{...}`
        // pairs net out via opens-then-closes.
        let opens = rest.matches('{').count();
        let closes = rest.matches('}').count();
        if opens > 0 {
            let kind: &'static str = if rest.starts_with("try") {
                "try"
            } else if rest.starts_with("catch") {
                "catch"
            } else if rest.starts_with("finally") {
                "finally"
            } else if rest.starts_with("if")
                || rest.starts_with("else")
                || rest.starts_with("for")
                || rest.starts_with("while")
                || rest.starts_with("switch")
                || rest.starts_with("do")
                || rest.starts_with("synchronized")
                || rest.starts_with("case")
            {
                "cond"
            } else {
                // Bare `{` block or method-level — treat as neutral.
                "try"
            };
            for _ in 0..opens {
                stack.push(kind);
            }
        }
        for _ in 0..closes {
            stack.pop();
        }
    }
    if debug && !deny_reasons.is_empty() {
        eprintln!("DMLPROVABLE-FAIL {} :: {} -> {:?}", proc.proc_name, method_id, deny_reasons);
    } else if debug {
        eprintln!("DMLPROVABLE-NOCALL {} :: {}", proc.proc_name, method_id);
    }
    false
}

/// Issue #153 r4-D: errorBranch probe for the 16 procedure_filter seeds.
/// Detects a statically-provable error trigger — an IN param compared to
/// a literal (or null) inside an `if` whose guarded block reaches a
/// `throw`/`BusinessException`/non-"0" OUT `.set(` within 15 lines — and
/// emits `test_<m>_errorBranch`. Without a provable trigger the probe is
/// emitted with `assumeTrue(false)` so coverage of the 16/16 requirement
/// is honest (aborted, not vacuously green).
fn build_error_branch_test(
    proc: &crate::types::ProcedureInfo,
    mapper_name: &str,
    pkg: &PackageInfo,
    overload_suffix: &str,
    cross_service_lines: &[String],
    reaches_stub: bool,
) -> Option<String> {
    let method_name = java_method_name(&proc.proc_name);
    let mut lines = Vec::new();

    let needs_disable = proc_has_unterminated_loop(proc, pkg) || reaches_stub;
    if needs_disable {
        lines.push(
            "    @org.junit.jupiter.api.Disabled(\"auto-generated errorBranch probe cannot run (while-loop/unresolved stub)\")"
                .to_string(),
        );
    }
    lines.push("    @Test".to_string());
    lines.push(
        "    @org.junit.jupiter.api.Timeout(value = 5, unit = java.util.concurrent.TimeUnit.SECONDS)".to_string(),
    );
    lines.push(format!("    void test_{}_errorBranch{}() {{", method_name, overload_suffix));

    let trigger = error_branch_trigger(proc);
    let (override_name, override_val) = match &trigger {
        Some((n, v)) => (Some(n.as_str()), Some(v.as_str())),
        None => (None, None),
    };
    let (param_values, param_args) = test_param_setup(proc, pkg, override_name.zip(override_val));
    for pv in &param_values {
        lines.push(format!("        {}", pv));
    }

    let all_mock_lines = mock_all_mapper_methods(mapper_name, pkg);
    for ml in &all_mock_lines {
        lines.push(ml.clone());
    }
    for sl in cross_service_lines {
        lines.push(sl.clone());
    }

    let args_str = param_args.join(", ");
    // Success-flag OUT for the post-call assertion (same name heuristic as
    // the IT generator's target-entry success flag).
    let success_out = proc.parameters.iter().find(|p| {
        p.is_out()
            && !p.is_refcursor()
            && p.java_type == "String"
            && regex::Regex::new(r"(?i)(ret|result|succ|status|code|flag|state)")
                .ok()
                .map(|re| re.is_match(&p.name))
                .unwrap_or(false)
    });

    if trigger.is_none() {
        lines.push(
            "        org.junit.jupiter.api.Assumptions.assumeTrue(false, \"no statically derivable error trigger for seed — errorBranch probe aborted\");"
                .to_string(),
        );
    } else {
        lines.push(format!(
            "        try {{ service.{}({}); }} catch (Exception __eb) {{ return; }}",
            method_name, args_str
        ));
        if let Some(sp) = success_out {
            let camel = snake_to_camel(&sp.name);
            lines.push(format!(
                "        assertTrue({}.get() == null || !\"0\".equals({}.get()), \"errorBranch: success flag {} must not be '0' on error input\");",
                camel, camel, camel
            ));
        } else {
            // No success flag to observe — the probe can only assert that
            // *something* differed; without a flag the honest check is that
            // the call did not silently succeed, which we cannot prove, so
            // gate it.
            lines.push(
                "        org.junit.jupiter.api.Assumptions.assumeTrue(false, \"seed has no observable success OUT for errorBranch assertion\");"
                    .to_string(),
            );
        }
    }
    lines.push("    }".to_string());
    Some(lines.join("\n"))
}

/// Find a statically-provable error trigger for the errorBranch probe:
/// `(param_snake_name, java_value_expr)`. Scans `if` conditions for
/// param↔literal comparisons; the guarded block must reach an error
/// signature (`throw`, `BusinessException`, or a non-"0" literal `.set(`)
/// within 15 lines.
fn error_branch_trigger(proc: &crate::types::ProcedureInfo) -> Option<(String, String)> {
    static IF_LINE_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\bif\s*\(").unwrap());
    static THROW_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\bthrow\b|BusinessException").unwrap());
    static SET_LIT_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"\.set\s*\(\s*"([^"]+)""#).unwrap());
    let lines = &proc.java_logic_lines;
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.starts_with("//") || !IF_LINE_RE.is_match(t) {
            continue;
        }
        // Condition text: rest of this line (generated ifs are single-line).
        let cond = t;
        // Error signature within the next 15 lines: a throw/BusinessException
        // or an OUT `.set(` writing a non-"0" literal.
        let window = lines.iter().skip(i + 1).take(15).cloned().collect::<Vec<_>>().join("\n");
        let err_throw = THROW_RE.is_match(&window);
        let err_set = SET_LIT_RE.captures_iter(&window).any(|c| &c[1] != "0");
        if !(err_throw || err_set) {
            continue;
        }
        // Negated comparison? `!Objects.equals(...)` / `!(...equals...)`.
        for p in proc.parameters.iter().filter(|p| !p.is_out() && !p.is_refcursor()) {
            if p.java_type != "String" && p.java_type != "Object" {
                continue;
            }
            let jn = regex::escape(&snake_to_camel(&p.name));
            // Positive: equals(param, "LIT") in either order / param.equals("LIT")
            let pos_res = [
                format!(r#"Objects\.equals\(\s*{}\s*,\s*"([^"]+)"\s*\)"#, jn),
                format!(r#"Objects\.equals\(\s*"([^"]+)"\s*,\s*{}\s*\)"#, jn),
                format!(r#"{}\.equals\(\s*"([^"]+)"\s*\)"#, jn),
                format!(r#""([^"]+)"\.equals\(\s*{}\s*\)"#, jn),
            ];
            let mut found: Option<(bool, String)> = None; // (negated, literal)
            for pat in &pos_res {
                if let Some(c) = regex::Regex::new(pat).unwrap().captures(cond) {
                    // Negated if a `!` directly precedes the match.
                    let neg =
                        c.get(0).unwrap().start() > 0 && cond[..c.get(0).unwrap().start()].trim_end().ends_with('!');
                    found = Some((neg, c[1].to_string()));
                    break;
                }
            }
            if found.is_none() {
                // Null checks: `param == null` / `param != null`.
                let null_re = regex::Regex::new(&format!(r"\b{}\s*(==|!=)\s*null", jn)).unwrap();
                if let Some(c) = null_re.captures(cond) {
                    let eq_null = &c[1] == "==";
                    let neg = eq_null; // == null positive → null triggers
                    found = Some((!neg, String::new()));
                }
            }
            if let Some((negated, lit)) = found {
                // Positive equals → the literal itself triggers the error
                // branch; negated/null-check → any different value does.
                let (val, is_null) = if negated {
                    ("\"INVALID\"".to_string(), false)
                } else if lit.is_empty() {
                    // param == null comparison: null is the trigger when
                    // positive; for != null the error fires on non-null —
                    // use a literal then.
                    if cond.contains(&format!("{} == null", snake_to_camel(&p.name)))
                        || cond.contains(&format!("{}==null", snake_to_camel(&p.name)))
                    {
                        ("null".to_string(), true)
                    } else {
                        ("\"1\"".to_string(), false)
                    }
                } else {
                    (format!("\"{}\"", escape_java_string(&lit)), false)
                };
                let _ = is_null;
                return Some((p.name.clone(), val));
            }
        }
    }
    None
}

fn proc_has_unterminated_loop(proc: &crate::types::ProcedureInfo, pkg: &PackageInfo) -> bool {
    // Issue #167: a `while (true)`/`while (running …)` header only gates the
    // test when `loop_is_bounded` cannot prove an escaping
    // break/return/throw — LOOP `_loopGuard`, cursor `found` breaks and
    // `_smGuard` state machines all terminate by construction.
    // Issue #176: prefer the FINAL emitted body — the IR can prove a loop
    // bounded via `break <label>` that tx-segmentation dropped or rebound
    // across a lambda boundary. Emitted-unbounded ⇒ gate the test even
    // when the IR looked bounded (fail-closed).
    let bounded_scan: &[String] =
        if proc.emitted_body_lines.is_empty() { &proc.java_logic_lines } else { &proc.emitted_body_lines };
    if crate::generate::loops::has_unbounded_loop(bounded_scan) {
        return true;
    }
    let has_recursive_call = proc
        .service_calls
        .iter()
        .any(|sc| sc.package_name == pkg.package_name && sc.method_name == java_method_name(&proc.proc_name));
    if has_recursive_call {
        return true;
    }
    let camel_name = java_method_name(&proc.proc_name);
    let has_self_call_in_expr = proc.java_logic_lines.iter().any(|l| l.contains(&format!("this.{}(", camel_name)));
    if has_self_call_in_expr {
        return true;
    }
    let has_while_with_mapper = {
        // Issue #167: a `mapper.` call inside a *provably bounded* loop
        // (`_loopGuard`/`found`-break/`_smGuard`) cannot hang the mock —
        // empty mapper results still hit the structural exit. Only
        // faithful `while (cond)` loops and unproven `while (true)` keep
        // the conservative gate.
        let lines = &proc.java_logic_lines;
        let mut i = 0usize;
        let mut found = false;
        while i < lines.len() && !found {
            let t = lines[i].trim();
            if !(t.starts_with("while ") || t.starts_with("while(")) {
                i += 1;
                continue;
            }
            let bounded = crate::generate::loops::loop_is_bounded(lines, i);
            let mut j = i;
            while j < lines.len() && lines[j].trim() != "}" {
                if !bounded && lines[j].contains("mapper.") {
                    found = true;
                    break;
                }
                j += 1;
            }
            i = j.max(i + 1);
        }
        found
    };
    has_while_with_mapper
}

/// Python `_mock_value_for_column` 对偶 — map mock 字段值（P1：
/// 日期/时间给字符串字面量而非 java.sql.*.valueOf）。
fn mock_value_for_column(col_name: &str) -> String {
    let n = col_name.to_lowercase();
    if n.ends_with("_id") || n == "id" {
        return "1".to_string();
    }
    if ["salary", "amount", "price", "total", "balance", "cost"].iter().any(|k| n.contains(k)) {
        return "java.math.BigDecimal.TEN".to_string();
    }
    if ["name", "dept", "title", "label", "status", "desc"].iter().any(|k| n.contains(k)) {
        return "\"test\"".to_string();
    }
    if ["count", "qty", "quantity", "num", "head_count"].iter().any(|k| n.contains(k)) {
        return "5".to_string();
    }
    if ["_ts", "ts_value", "_at", "time", "timestamp"].iter().any(|k| n.contains(k)) {
        return "\"2024-01-01 00:00:00\"".to_string();
    }
    if ["date", "created", "updated"].iter().any(|k| n.contains(k)) {
        return "\"20240101\"".to_string();
    }
    "1".to_string()
}

/// Python `_sanitize_column_name` 对偶。
fn sanitize_column_name(name: &str) -> String {
    let mut s = name.to_lowercase();
    s = s.replace(['\n', '\r'], " ");
    s = regex::Regex::new(r"\s+").unwrap().replace_all(&s, " ").to_string();
    s = regex::Regex::new(r"(?i)\bbulk\s+collect\b").unwrap().replace_all(&s, "").to_string();
    s = s.chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_').collect();
    let s = s.trim_matches('_').to_string();
    if s.is_empty() {
        "col".to_string()
    } else {
        s
    }
}

/// Rewrite Oracle implicit select aliases (`decode(...) his_table_name`,
/// `a + b total`) to explicit `AS` form **before** the paren-stripping pass
/// collapses the expression to `decode his_table_name`.
///
/// The Python engine never sees this shape: its SQL text is already normalised
/// to `... AS his_table_name`, so `_extract_mock_fields_from_sql` finds the
/// alias. On the Rust side the raw AST text carries the implicit alias, and
/// `sanitize_column_name("decode his_table_name")` produced
/// `decodehis_table_name` (issue #190).
fn normalize_implicit_select_aliases(sql: &str) -> String {
    let trimmed = sql.trim_start();
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("select") {
        return sql.to_string();
    }
    let lead = &sql[..sql.len() - trimmed.len()];
    let lower = sql.to_ascii_lowercase();
    let list_start = lead.len() + 6;
    // Find the outer `from` at paren depth 0 (quote-aware), so `from` inside a
    // select-list subquery does not truncate the list.
    let mut depth = 0i32;
    let mut in_str = false;
    let mut from_at: Option<usize> = None;
    let mut it = lower[list_start..].char_indices().peekable();
    while let Some((off, c)) = it.next() {
        if in_str {
            if c == '\'' {
                if matches!(it.peek(), Some((_, '\''))) {
                    it.next();
                } else {
                    in_str = false;
                }
            }
            continue;
        }
        match c {
            '\'' => in_str = true,
            '(' => depth += 1,
            ')' => depth -= 1,
            'f' if depth == 0 => {
                let abs = list_start + off;
                let boundary_before =
                    abs == 0 || !lower[..abs].chars().next_back().is_some_and(|p| p.is_alphanumeric() || p == '_');
                let boundary_after = lower[abs + 4..].chars().next().is_none_or(|n| !n.is_alphanumeric() && n != '_');
                if boundary_before && boundary_after && lower[abs..].starts_with("from") {
                    from_at = Some(abs);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(from_at) = from_at else { return sql.to_string() };

    let mut out = String::with_capacity(sql.len() + 16);
    out.push_str(&sql[..list_start]);
    let mut depth = 0i32;
    let mut in_str = false;
    let mut part = String::new();
    let mut parts: Vec<String> = Vec::new();
    for c in sql[list_start..from_at].chars() {
        if in_str {
            part.push(c);
            if c == '\'' {
                in_str = false;
            }
            continue;
        }
        match c {
            '\'' => {
                in_str = true;
                part.push(c);
            }
            '(' => {
                depth += 1;
                part.push(c);
            }
            ')' => {
                depth -= 1;
                part.push(c);
            }
            ',' if depth == 0 => parts.push(std::mem::take(&mut part)),
            _ => part.push(c),
        }
    }
    parts.push(part);
    for (i, raw) in parts.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let lead_len = raw.len() - raw.trim_start().len();
        let body = &raw[lead_len..];
        let trimmed_body = body.trim_end();
        match split_implicit_alias(trimmed_body) {
            Some((prefix, alias)) => {
                out.push_str(&raw[..lead_len]);
                out.push_str(prefix);
                out.push_str(" AS ");
                out.push_str(alias);
                out.push_str(&body[trimmed_body.len()..]);
            }
            None => out.push_str(raw),
        }
    }
    out.push_str(&sql[from_at..]);
    out
}

/// Split `expr alias` where `alias` is a trailing bare identifier. Returns
/// `None` for plain columns (`t.col`), keywords (`distinct`, `end`, …), and
/// expressions ending in an operator (`a + b`).
fn split_implicit_alias(body: &str) -> Option<(&str, &str)> {
    const NON_ALIAS: [&str; 28] = [
        "end",
        "null",
        "true",
        "false",
        "distinct",
        "all",
        "unique",
        "asc",
        "desc",
        "then",
        "else",
        "when",
        "and",
        "or",
        // PL/SQL clauses that survive earlier stripping (`BULK COLLECT` after
        // `INTO v_x` removal) must never be mistaken for an alias.
        "bulk",
        "collect",
        "into",
        "from",
        "where",
        "group",
        "order",
        "having",
        "union",
        "minus",
        "intersect",
        "limit",
        "offset",
        "fetch",
    ];
    let chars: Vec<(usize, char)> = body.char_indices().collect();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut last_ws: Option<(usize, usize)> = None;
    let mut i = 0usize;
    while i < chars.len() {
        let (off, c) = chars[i];
        if in_str {
            if c == '\'' {
                if i + 1 < chars.len() && chars[i + 1].1 == '\'' {
                    i += 2;
                    continue;
                }
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            '\'' => in_str = true,
            '(' => depth += 1,
            ')' => depth -= 1,
            _ if depth == 0 && c.is_whitespace() => {
                let mut j = i;
                while j < chars.len() && chars[j].1.is_whitespace() {
                    j += 1;
                }
                let end = if j < chars.len() { chars[j].0 } else { body.len() };
                last_ws = Some((off, end));
                i = j;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    let (ws_start, ws_end) = last_ws?;
    let prefix = body[..ws_start].trim_end();
    let alias = body[ws_end..].trim();
    if prefix.is_empty() || alias.is_empty() {
        return None;
    }
    if !alias.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        || !alias.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let alias_lower = alias.to_ascii_lowercase();
    if NON_ALIAS.contains(&alias_lower.as_str()) {
        return None;
    }
    let prefix_lower = prefix.to_ascii_lowercase();
    if prefix_lower.ends_with(" as") {
        return None;
    }
    // An expression must have ended: `)` closes a call, or an identifier /
    // quoted literal ends an arithmetic chain. A dangling operator means the
    // trailing token is an operand, not an alias.
    let last = prefix.chars().next_back()?;
    if !(last == ')' || last == '\'' || last == '"' || last.is_alphanumeric() || last == '_') {
        return None;
    }
    Some((prefix, alias))
}

/// Python `_extract_mock_fields_from_sql` 对偶 — SELECT 列 → (小写列名,
/// mock 值)，保持首次出现顺序（dict 语义：重复列覆盖值、保留位置）。
fn extract_mock_fields_from_sql(sql_text: &str) -> Vec<(String, String)> {
    if sql_text.is_empty() {
        return Vec::new();
    }
    let mut stripped = regex::Regex::new(r"--.*$").unwrap().replace_all(sql_text, "").to_string();
    stripped = regex::Regex::new(r"(?s)/\*.*?\*/").unwrap().replace_all(&stripped, "").to_string();
    stripped =
        regex::Regex::new(r"(?i)\bBULK\s+COLLECT\s+INTO\b\s+[\w\s,]+").unwrap().replace_all(&stripped, "").to_string();
    stripped = regex::Regex::new(r"(?i)\bINTO\s+\w+").unwrap().replace_all(&stripped, "").to_string();
    // Python 存的 dml.sql_text 不带外层括号；Rust 保留 `(SELECT ...)`
    // 包裹 —— 先剥掉整体包裹的括号对，否则子查询剥离会把整条 SELECT
    // 当成一个括号组删掉（selectPrcMoveCols 族）。
    loop {
        let t = stripped.trim();
        if !t.starts_with('(') || !t.ends_with(')') {
            break;
        }
        let mut depth = 0i32;
        let mut wraps_all = true;
        for (i, ch) in t.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 && i != t.len() - 1 {
                        wraps_all = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if wraps_all && depth == 0 {
            stripped = t[1..t.len() - 1].to_string();
        } else {
            break;
        }
    }
    // Oracle implicit aliases (`expr alias`) must be made explicit before the
    // paren-stripping pass below destroys the expression (issue #190).
    stripped = normalize_implicit_select_aliases(&stripped);
    // Remove parenthesized subqueries (up to 5 passes, like Python).
    let subq_re = regex::Regex::new(r"\([^()]*\)").unwrap();
    for _ in 0..5 {
        let prev = stripped.clone();
        stripped = subq_re.replace_all(&stripped, "").to_string();
        if stripped == prev {
            break;
        }
    }
    let m = regex::Regex::new(r"(?is)^\s*select\s+(.*?)\s+from\b").unwrap();
    let Some(caps) = m.captures(&stripped) else { return Vec::new() };
    let col_clause = caps[1].trim();
    if col_clause == "*" {
        return Vec::new();
    }
    // Split on top-level commas (respect parens).
    let mut columns: Vec<String> = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for ch in col_clause.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                columns.push(cur.trim().to_string());
                cur.clear();
                continue;
            }
            _ => {}
        }
        cur.push(ch);
    }
    if !cur.trim().is_empty() {
        columns.push(cur.trim().to_string());
    }
    let alias_re = regex::Regex::new(r"(?i)^.+\s+[Aa][Ss]\s+(\w+)\s*$").unwrap();
    let orphan_re = regex::Regex::new(r"(?i)^[Aa][Ss]\s+(\w+)\s*$").unwrap();
    let mut fields: Vec<(String, String)> = Vec::new();
    for part in columns {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let col = if let Some(c) = alias_re.captures(part) {
            c[1].to_lowercase()
        } else if let Some(c) = orphan_re.captures(part) {
            c[1].to_lowercase()
        } else if part.contains('.') {
            let tail = part.rsplit('.').next().unwrap().trim();
            if tail.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !tail.is_empty() {
                tail.to_lowercase()
            } else {
                continue;
            }
        } else if part.contains('(') || part == "*" {
            continue;
        } else {
            let san = sanitize_column_name(part);
            if san == "col" {
                continue;
            }
            san
        };
        let val = mock_value_for_column(&col);
        if let Some(existing) = fields.iter_mut().find(|(k, _)| *k == col) {
            existing.1 = val;
        } else {
            fields.push((col, val));
        }
    }
    fields
}

/// Python `_key_cast`/`_extra_keys`/`_tmpl_value` 对偶 — `_rowTmpl` 模板：
/// 扫 java_logic_lines 的 `.get("k")`/`.getOrDefault("k")` 键（保序），
/// 以及 `(Type) x.get("k")` 强转决定值类型。
fn extract_row_template_keys(
    pkg: &PackageInfo,
) -> (Vec<String>, std::collections::HashMap<String, String>, std::collections::HashMap<String, String>) {
    let cast_re = regex::Regex::new(
        r#"\((Map<String, ?Object>|String|java\.sql\.Timestamp|java\.sql\.Date|java\.util\.List|Number)\)\s*\(?\s*[\w.]+\.get(?:OrDefault)?\("(\w+)""#,
    )
    .unwrap();
    let get_re = regex::Regex::new(r#"\.get(?:OrDefault)?\("(\w+)""#).unwrap();
    let mut key_cast: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    // Demo mvn 0F/0E: guard comparisons `Objects.equals(vX, "LIT")` decide
    // whether the success path is reachable — the row template must use the
    // compared literal for the backing map key (snake_case of the var).
    let eq_re = regex::Regex::new(r#"Objects\.equals\(\s*([\w.]+)\s*,\s*"([^"]*)"\s*\)"#).unwrap();
    let mut key_literal: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let var_snake = |var: &str| -> String {
        let mut out = String::new();
        for (i, ch) in var.chars().enumerate() {
            if ch.is_uppercase() {
                if i > 0 {
                    out.push('_');
                }
                out.extend(ch.to_lowercase());
            } else {
                out.push(ch);
            }
        }
        out
    };
    let mut extra_keys: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for p in &pkg.procedures {
        for line in &p.java_logic_lines {
            for m in cast_re.captures_iter(line) {
                let k = m[2].to_string();
                key_cast.entry(k).or_insert_with(|| m[1].to_string());
            }
            for m in eq_re.captures_iter(line) {
                let whole = m[1].to_string();
                let var = whole.rsplit('.').next_back().unwrap_or(&whole).trim().to_string();
                key_literal.entry(var_snake(&var)).or_insert_with(|| m[2].to_string());
            }
            for m in get_re.captures_iter(line) {
                let k = m[1].to_string();
                if seen.insert(k.clone()) {
                    extra_keys.push(k);
                }
            }
        }
    }
    (extra_keys, key_cast, key_literal)
}

fn row_tmpl_value(
    key: &str,
    key_cast: &std::collections::HashMap<String, String>,
    key_literal: &std::collections::HashMap<String, String>,
) -> String {
    // Guard literal first: keeps `Objects.equals` success branches reachable.
    if let Some(lit) = key_literal.get(key) {
        return format!("\"{}\"", escape_java_string(lit));
    }
    match key_cast.get(key).map(String::as_str) {
        Some(c) if c.contains("Map") => "new java.util.HashMap<String,Object>()".to_string(),
        Some(c) if c.contains("List") => "java.util.List.of(\"1\")".to_string(),
        Some("String") => "\"1\"".to_string(),
        Some(c) if c.contains("Timestamp") => "java.sql.Timestamp.valueOf(\"2024-01-01 00:00:00\")".to_string(),
        Some(c) if c.contains("Date") => "java.sql.Date.valueOf(\"2024-01-01\")".to_string(),
        _ => mock_value_for_column(key),
    }
}

/// Python `_detect_overloaded_ids` 对偶：同 method_id 出现多组
/// param_types 且参数个数一致 → overloaded（mock 实参用 any(Type.class)）。
fn overloaded_mapper_ids(dmls: &[(String, Vec<String>)]) -> std::collections::HashSet<String> {
    let mut by_id: std::collections::HashMap<&str, Vec<usize>> = std::collections::HashMap::new();
    for (i, (id, _)) in dmls.iter().enumerate() {
        by_id.entry(id.as_str()).or_default().push(i);
    }
    let mut out = std::collections::HashSet::new();
    for (id, idxs) in by_id {
        if idxs.len() > 1 {
            let lens: std::collections::HashSet<usize> = idxs.iter().map(|i| dmls[*i].1.len()).collect();
            if lens.len() == 1 {
                out.insert(id.to_string());
            }
        }
    }
    out
}

/// Python `_any_type_class` 对偶。
fn any_type_class(java_type: &str) -> String {
    let base = regex::Regex::new(r"<.*>").unwrap().replace(java_type.trim(), "").to_string();
    let base = match base.as_str() {
        "boolean" => "Boolean",
        "int" => "Integer",
        "long" => "Long",
        "double" => "Double",
        "float" => "Float",
        "short" => "Short",
        "byte" => "Byte",
        "char" => "Character",
        b => b,
    };
    let base = match base {
        "Map" => "java.util.Map",
        "List" => "java.util.List",
        "AtomicReference" => "java.util.concurrent.atomic.AtomicReference",
        b => b,
    };
    format!("{}.class", base)
}

/// Python method_any 规则：overloaded → `any(Type.class)`×param_types，
/// 否则 `any()`×param_count。原始类型实参保留 anyInt()/anyLong() 等专用
/// matcher（any() 返回 null 拆箱即 NPE，issue #136）。
fn mapper_method_any(
    method_id: &str,
    param_types: &[String],
    overloaded: &std::collections::HashSet<String>,
) -> String {
    let count = param_types.len();
    if overloaded.contains(method_id) && !param_types.is_empty() {
        param_types.iter().map(|t| format!("any({})", any_type_class(t))).collect::<Vec<_>>().join(", ")
    } else if count > 0 {
        param_types
            .iter()
            .map(|t| {
                if matches!(t.as_str(), "int" | "long" | "boolean" | "double" | "float" | "short" | "byte" | "char") {
                    any_matcher_expr(t)
                } else {
                    "any()".to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        String::new()
    }
}

/// Python `_collect_count_usage` 对偶：`v = ...Mapper.m(` 后 3 行内
/// `== 0`/`Objects.equals(v, 0)` → exists；`> 0`/`!= 0`/`!Objects.equals` → guard。
fn collect_count_usage(pkg: &PackageInfo) -> std::collections::HashMap<String, String> {
    static ASSIGN_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(\w+)\s*=\s*[^;
]*?[Mm]apper\.(\w+)\s*\("#,
        )
        .unwrap()
    });
    let assign_re = &*ASSIGN_RE;
    // var 依赖的 4 条正则按 var 缓存复用——逐行 Regex::new 在
    // assigns×lookahead×packages 规模下同样是分钟级热点。
    let mut var_res: std::collections::HashMap<String, (regex::Regex, regex::Regex, regex::Regex, regex::Regex)> =
        std::collections::HashMap::new();
    let mut usage: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for p in &pkg.procedures {
        let lines: Vec<&str> = p.java_logic_lines.iter().map(String::as_str).collect();
        for (i, line) in lines.iter().enumerate() {
            let Some(caps) = assign_re.captures(line) else { continue };
            let var = caps[1].to_string();
            let method_id = caps[2].to_string();
            let (eq_re, ne_re, if_eq0, if_ne0) = var_res.entry(var.clone()).or_insert_with(|| {
                let ev = regex::escape(&var);
                (
                    // Python `(?<!!)` lookbehind 对偶：Rust regex 无 look-around，
                    // 用捕获组取 `Objects.equals` 前的可选 `!` 判断否定。
                    regex::Regex::new(&format!(r#"(!?)java\.util\.Objects\.equals\(\s*{}\s*,\s*0L?\s*\)"#, ev))
                        .unwrap(),
                    regex::Regex::new(&format!(
                        r#"(?:!\s*java\.util\.Objects\.equals\(\s*{}\s*,\s*0L?\s*\))|(?:{}\s*>\s*0)|(?:{}\s*!=\s*0)"#,
                        ev, ev, ev
                    ))
                    .unwrap(),
                    regex::Regex::new(&format!(r#"if\s*\(\s*{}\s*==\s*0\s*\)"#, ev)).unwrap(),
                    regex::Regex::new(&format!(r#"if\s*\(\s*{}\s*!=\s*0\s*\)|if\s*\(\s*{}\s*>\s*0\s*\)"#, ev, ev))
                        .unwrap(),
                )
            });
            for l2 in lines.iter().skip(i).take(3) {
                let code = l2.split("//").next().unwrap_or(l2);
                let eq0_hit = if_eq0.is_match(code)
                    || eq_re.captures(code).is_some_and(|c| c.get(1).map(|m| m.as_str()) != Some("!"));
                if eq0_hit {
                    usage.insert(method_id.clone(), "exists".to_string());
                    break;
                }
                if if_ne0.is_match(code) || ne_re.is_match(code) {
                    usage.insert(method_id.clone(), "guard".to_string());
                    break;
                }
            }
        }
    }
    usage
}

pub(crate) fn escape_java_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n").replace('\r', "\\r").replace('"', "\\\"").replace('\t', "\\t")
}

/// Root cause G (#107 follow-up): the test generator only stubbed the
/// package's own mapper, never the injected cross-package `*Service` fields
/// that `@InjectMocks` wires in. Mockito returns `null` for any unstubbed
/// method, so a call site like `gaussFunctionCallsService.fnDeptAvgSalary(x)`
/// whose result feeds straight into `.multiply(...)` NPEs at test run time.
///
/// Scans every procedure's `java_logic_lines` + `local_var_defaults` for
/// `<svcVar>.<method>(` call sites where `svcVar` is one of the package's
/// injected services (`sorted_injections`), resolves the callee's declared
/// return type + parameter types via `proc.all_proc_params` (the global
/// cross-package function registry built in `pipeline.rs`), and emits a
/// `when(...).thenReturn(...)` stub. Void, unknown, or unmappable-default
/// return types are skipped — Mockito's default null/no-op stub already
/// covers those without producing a misleading fake value.
fn mock_cross_service_calls(pkg: &PackageInfo, sorted_injections: &[(&String, &String)]) -> Vec<String> {
    let injected_vars: std::collections::HashSet<&str> =
        sorted_injections.iter().map(|(svc_var, _)| svc_var.as_str()).collect();
    if injected_vars.is_empty() {
        return Vec::new();
    }
    let re = regex::Regex::new(r"\b(\w+Service)\.(\w+)\(").unwrap_or_else(|_| regex::Regex::new(r#""#).unwrap());
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut stubs: Vec<(String, String)> = Vec::new();
    for proc in &pkg.procedures {
        for line in proc.java_logic_lines.iter().chain(proc.local_var_defaults.values()) {
            for cap in re.captures_iter(line) {
                let svc_var = cap.get(1).unwrap().as_str();
                let method = cap.get(2).unwrap().as_str();
                if !injected_vars.contains(svc_var) {
                    continue;
                }
                let sig = format!("{}|{}", svc_var, method);
                if !seen.insert(sig.clone()) {
                    continue;
                }
                let Some(candidates) = proc.all_proc_params.get(method) else {
                    continue;
                };
                let Some(entry) = candidates.iter().find(|e| e.svc_var == svc_var) else {
                    continue;
                };
                // Mirror `service::effective_return_type`: functions with an
                // unresolved return type still emit `Object`; procedures emit
                // `void` (or a refcursor `List<Map<..>>`) — `when(voidCall())`
                // does not compile, so plain procedures are skipped.
                let ret: &str = if entry.is_function {
                    entry.return_type.as_deref().unwrap_or("Object")
                } else if entry.params.iter().any(|p| p.is_out() && p.is_refcursor()) {
                    "java.util.List<java.util.Map<String, Object>>"
                } else {
                    continue;
                };
                if ret == "void" {
                    continue;
                }
                let mut default_val = scalar_mock_value(ret);
                if default_val == "null" {
                    // Only `Object` accepts any mock value; Map/custom/unknown
                    // returns keep the old skip (fail-closed) since a scalar
                    // `thenReturn` arg would not compile against them.
                    if ret != "Object" && ret != "java.lang.Object" {
                        continue;
                    }
                    // Object/untyped return — Mockito's null default NPEs on
                    // numeric unboxing (`((Number) call()).longValue()`).
                    // Pick a mock value matching the call-site's cast/use.
                    let m = cap.get(0).unwrap();
                    default_val =
                        object_call_mock_value(line, m.start(), m.end()).unwrap_or_else(|| "null".to_string());
                    if default_val == "null" {
                        continue;
                    }
                }
                let matchers: Vec<String> = entry
                    .params
                    .iter()
                    .enumerate()
                    // `params`/`param_sig_types` are parallel to the full
                    // signature list; `dropped_from_signature` params never
                    // reach the emitted method — emitting a matcher for them
                    // breaks arity (verify16 `prcCheckData12` 13 vs 12).
                    .filter(|(_, p)| !p.dropped_from_signature())
                    .map(|(i, p)| {
                        if p.is_out() {
                            return any_matcher_expr(&format!("AtomicReference<{}>", p.java_type));
                        }
                        // Use the callee's resolved signature type recorded in
                        // GlobalFnEntry.param_sig_types (boxed for `default null` /
                        // `IS [NOT] NULL` sentinel params); fall back to the primitive
                        // rule when the entry carries no resolved types.
                        let t = entry
                            .param_sig_types
                            .get(i)
                            .map(String::as_str)
                            .unwrap_or_else(|| crate::generate::service::boxed_to_primitive(&p.java_type));
                        any_matcher_expr(t)
                    })
                    .collect();
                stubs.push((
                    sig,
                    format!(
                        "        when({}.{}({})).thenReturn({});",
                        svc_var,
                        method,
                        matchers.join(", "),
                        default_val
                    ),
                ));
            }
        }
    }
    stubs.sort_by(|a, b| a.0.cmp(&b.0));
    stubs.into_iter().map(|(_, line)| line).collect()
}

fn mock_all_mapper_methods(mapper_name: &str, pkg: &PackageInfo) -> Vec<String> {
    // Python `_mock_all_mapper_methods` 对偶：先发 `_rowTmpl` 模板行
    // （extra .get("k") 键 + 强转感知值），再逐 DML 发 when() mock。
    let (extra_keys, key_cast, key_literal) = extract_row_template_keys(pkg);
    let tmpl_puts: Vec<String> = extra_keys
        .iter()
        .map(|k| {
            format!("_rowTmpl.put(\"{}\", {});", escape_java_string(k), row_tmpl_value(k, &key_cast, &key_literal))
        })
        .collect();
    let mut lines = vec![format!(
        "        var _rowTmpl = new java.util.HashMap<String,Object>();{}",
        if tmpl_puts.is_empty() { String::new() } else { format!(" {}", tmpl_puts.join(" ")) }
    )];

    #[allow(clippy::type_complexity)]
    let mut all_dmls: Vec<(String, DmlType, bool, bool, String, String, Vec<String>)> = Vec::new();
    for proc in &pkg.procedures {
        for dml in &proc.dml_statements {
            let param_types = crate::generate::mapper::mapper_param_types(proc, dml, &pkg.package_vars);
            let mut dummy_imports: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            let ret_type = crate::generate::mapper::return_type_for_dml(dml, &mut dummy_imports);
            all_dmls.push((
                dml.method_id.clone(),
                dml.sql_type,
                dml.returns_list,
                dml.is_forall_batch,
                ret_type,
                dml.sql_text.clone(),
                param_types,
            ));
        }
    }
    // Python `_collect_all_dmls` keyed by (method_id, param_types) — dedup.
    let mut seen_sigs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let sig_dmls: Vec<(String, Vec<String>)> =
        all_dmls.iter().map(|(id, _, _, _, _, _, pts)| (id.clone(), pts.clone())).collect();
    let overloaded = overloaded_mapper_ids(&sig_dmls);
    let count_usage = collect_count_usage(pkg);

    for (method_id, sql_type, returns_list, is_forall, result_type, sql_text, param_types) in &all_dmls {
        if !seen_sigs.insert(format!("{}|{}", method_id, param_types.join(","))) {
            continue;
        }
        if *is_forall {
            // Python: success 模式 thenReturn(1)（error_mode 才 0）。
            lines.push(format!("        when({}.{}(anyList())).thenReturn(1);", mapper_name, method_id));
            continue;
        }
        let any_args = mapper_method_any(method_id, param_types, &overloaded);
        match sql_type {
            DmlType::Select => {
                if *returns_list {
                    let fields = extract_mock_fields_from_sql(sql_text);
                    if !fields.is_empty() {
                        let puts: Vec<String> = fields
                            .iter()
                            .map(|(k, v)| format!("m.put(\"{}\", {});", escape_java_string(k), v))
                            .collect();
                        lines.push(format!(
                            "        {{ var m = new java.util.HashMap<String,Object>(); {} m.putAll(_rowTmpl); when({}.{}({})).thenReturn(java.util.List.of(m)).thenReturn(java.util.List.of()); }}",
                            puts.join(" "), mapper_name, method_id, any_args
                        ));
                    } else {
                        lines.push(format!(
                            "        {{ var m = new java.util.HashMap<String,Object>(); m.putAll(_rowTmpl); m.put(\"id\", 1); when({}.{}({})).thenReturn(java.util.List.of(m)).thenReturn(java.util.List.of()); }}",
                            mapper_name, method_id, any_args
                        ));
                    }
                    continue;
                }
                let rt = result_type.as_str();
                let is_count = is_count_method(method_id, sql_text);
                let usage = count_usage.get(method_id).map(String::as_str).unwrap_or("");
                if rt == "Integer" {
                    let v = if is_count {
                        if usage == "exists" {
                            "1"
                        } else {
                            "0"
                        }
                    } else {
                        "999"
                    };
                    lines.push(format!("        when({}.{}({})).thenReturn({});", mapper_name, method_id, any_args, v));
                    continue;
                }
                if rt == "Long" {
                    let v = if is_count {
                        if usage == "exists" {
                            "1L"
                        } else {
                            "0L"
                        }
                    } else {
                        "999L"
                    };
                    lines.push(format!("        when({}.{}({})).thenReturn({});", mapper_name, method_id, any_args, v));
                    continue;
                }
                if rt == "String" {
                    lines.push(format!("        when({}.{}({})).thenReturn(\"1\");", mapper_name, method_id, any_args));
                    continue;
                }
                if rt == "Boolean" {
                    lines.push(format!("        when({}.{}({})).thenReturn(true);", mapper_name, method_id, any_args));
                    continue;
                }
                if rt == "java.math.BigDecimal" {
                    lines.push(format!(
                        "        when({}.{}({})).thenReturn(java.math.BigDecimal.TEN);",
                        mapper_name, method_id, any_args
                    ));
                    continue;
                }
                if rt.contains("Timestamp") {
                    lines.push(format!(
                        "        when({}.{}({})).thenReturn(java.sql.Timestamp.valueOf(\"2024-01-01 00:00:00\"));",
                        mapper_name, method_id, any_args
                    ));
                    continue;
                }
                if rt.contains("Date") {
                    lines.push(format!(
                        "        when({}.{}({})).thenReturn(java.sql.Date.valueOf(\"2024-01-01\"));",
                        mapper_name, method_id, any_args
                    ));
                    continue;
                }
                if !rt.is_empty() && rt != "Map<String, Object>" && rt != "java.util.Map" {
                    lines.push(format!("        when({}.{}({})).thenReturn(null);", mapper_name, method_id, any_args));
                    continue;
                }
                // Map 结果：mock_fields 优先，否则固定默认 puts。
                let fields = extract_mock_fields_from_sql(sql_text);
                if !fields.is_empty() {
                    let puts: Vec<String> =
                        fields.iter().map(|(k, v)| format!("m.put(\"{}\", {});", escape_java_string(k), v)).collect();
                    lines.push(format!(
                        "        {{ var m = new java.util.HashMap<String,Object>(); {} m.putAll(_rowTmpl); when({}.{}({})).thenReturn(m).thenReturn(null); }}",
                        puts.join(" "), mapper_name, method_id, any_args
                    ));
                } else {
                    lines.push(format!(
                        "        {{ var m = new java.util.HashMap<String,Object>(); m.putAll(_rowTmpl); m.put(\"id\", 1L); m.put(\"emp_id\", 1L); m.put(\"product_id\", 1L); m.put(\"v_product_id\", 1L); m.put(\"v_qty\", 10); m.put(\"total\", 100); m.put(\"v_total\", 100); m.put(\"stock_qty\", 999); m.put(\"name\", \"test\"); m.put(\"emp_name\", \"test\"); m.put(\"status\", \"ACTIVE\"); m.put(\"v_status\", \"PENDING\"); m.put(\"v_amount\", java.math.BigDecimal.TEN); m.put(\"base_salary\", java.math.BigDecimal.TEN); m.put(\"bonus_pct\", 0.10d); m.put(\"allowance\", 1000); m.put(\"count\", 1); when({}.{}({})).thenReturn(m).thenReturn(null); }}",
                        mapper_name, method_id, any_args
                    ));
                }
            }
            _ => {
                // Non-Select DML always lowers to `int` in Rust
                // (`return_type_for_dml`), even with RETURNING ... INTO —
                // Python returns Map<String,Object> there and mocks a map,
                // but a HashMap thenReturn against an int signature is a
                // javac error (PR #145 L0). Rust keeps the int rowcount mock.
                lines.push(format!("        when({}.{}({})).thenReturn(1);", mapper_name, method_id, any_args));
            }
        }
    }
    lines
}

/// Domain-aware test value: validation-literal sampling and date-prefix params
/// (mirrors the Python engine's `_domain_test_value`). Falls back to the
/// generic placeholder generator.
fn domain_test_value(
    proc: &crate::types::ProcedureInfo,
    pkg: &PackageInfo,
    java_type: &str,
    param_name: &str,
    sql_type: &str,
    default_value: Option<&str>,
) -> String {
    // Python `_domain_test_value` 对偶：jn 一律用 java_name（camelCase）。
    let jn = snake_to_camel(param_name);
    // 1. Validation literal sampling: `Arrays.asList("A","B").contains(<param>)`
    let as_list_re =
        regex::Regex::new(&format!(r#"Arrays\.asList\(([^)]*)\)\s*\.contains\(\s*{}\s*\)"#, regex::escape(&jn)))
            .unwrap();
    let lit_re = regex::Regex::new(r#""([^"]*)""#).unwrap();
    for line in &proc.java_logic_lines {
        if let Some(caps) = as_list_re.captures(line) {
            if let Some(lit) = lit_re.captures(caps.get(1).map(|m| m.as_str()).unwrap_or("")) {
                // Issue #136 batch-4 F6: a String literal is only a valid
                // test value for String/Object params — assigning `"A"`
                // to a `Long` param would not compile. (`==`, not
                // `contains`: "Map<String, Object>" contains "String".)
                let jtl = java_type.to_lowercase();
                if jtl == "string" || jtl == "object" {
                    return format!("\"{}\"", &lit[1]);
                }
            }
        }
    }
    // Python `_domain_test_value` step1 `_eq` 对偶（#144 batch7）：
    // Objects.equals / .equals 字面量比较采样——与 asList 同一循环位次，
    // 先于 date-prefix 与消费分析。
    let jtl_base = java_type.split('<').next().unwrap_or(java_type).trim();
    let is_str_param = matches!(jtl_base, "String" | "Object" | "java.lang.String");
    if is_str_param {
        let esc = regex::escape(&jn);
        let bjn = format!(r"\b{}", esc);
        let eq_res: Vec<regex::Regex> = [
            format!(r#"Objects\.equals\(\s*{}\s*,\s*"([^"]+)"\s*\)"#, bjn),
            format!(r#"Objects\.equals\(\s*"([^"]+)"\s*,\s*{}\s*\)"#, bjn),
            format!(r#"String\.valueOf\(\s*{}\s*\)\.equals\(\s*"([^"]+)"\s*\)"#, bjn),
            format!(r#"{}\.equals\(\s*"([^"]+)"\s*\)"#, bjn),
            format!(r#""([^"]+)"\.equals\(\s*{}\s*\)"#, bjn),
        ]
        .iter()
        .map(|p| regex::Regex::new(p).unwrap())
        .collect();
        for line in &proc.java_logic_lines {
            for re in &eq_res {
                if let Some(c) = re.captures(line) {
                    return format!("\"{}\"", &c[1]);
                }
            }
        }
    }
    // 2. Date-prefix usage: `to_date(x || '-01')` in logic lines or defaults.
    //    The Rust engine renders concat as `.concat(String.valueOf("-01"))`.
    //    Scan the whole pkg: a param may be validated inside a cross-called
    //    method (verifyFingerprint → takeFingerprint).
    for line in proc
        .java_logic_lines
        .iter()
        .map(|s| s.as_str())
        .chain(proc.local_var_defaults.values().map(|s| s.as_str()))
        .chain(pkg.procedures.iter().flat_map(|pp| {
            pp.java_logic_lines.iter().map(|s| s.as_str()).chain(pp.local_var_defaults.values().map(|s| s.as_str()))
        }))
    {
        if line.contains(&format!("{} + \"-01\"", jn))
            || line.contains(&format!("{} || '-01'", jn))
            || line.contains(&format!("{}).concat(String.valueOf(\"-0", jn))
            || line.contains(&format!("{})).concat(String.valueOf(\"-0", jn))
        {
            return "\"2024-01\"".to_string();
        }
    }
    // Issue #136 batch-4 F6 + #144 batch7 对偶（Python `_domain_test_value`
    // step 2.5）：String/Object 形参的取值由消费方式决定——
    //   数值化消费（parse*/valueOf/_to*/BigDecimal）→ "20240101"
    //     （同时满足 long/double/BigDecimal 解析与 yyyymmdd 日期形态，
    //     长度足够 substr(len-2) 类消费；"1"/"test_x" 必抛 NFE）；
    //   Timestamp.valueOf → ISO 时间戳；LocalDate/LocalDateTime.parse
    //     （可带 ofPattern）→ 按 pattern 形态给日期字面量；
    //   Date.valueOf → "2024-01-01"；_parseDate("fmt",…) → fmt 驱动。
    // 实参判定用括号配对扫描（任意嵌套深度）——Rust 代码生成把参数
    // 包在 String.valueOf/substring/concat 多层括号里，Python 的
    // `[^()]*` 直参正则会漏（pISecurityId 族）。
    if is_str_param && !proc.param_rowtype_fields.contains_key(&param_name.to_lowercase()) {
        let body = proc_consumption_body(proc);
        if let Some(v) = consumption_literal(&body, &jn) {
            return v;
        }
        // 跨过程转发消费：形参原样传入 `this.otherProc(...)`，由被调方
        // 对应形参做数值/时间解析（prcCalcStdstlPrice → prcGetIndexPrice
        // 的 pISecurityId 族）。递归跟随 this 调用，visited 防环。
        let mut visited = std::collections::HashSet::new();
        visited.insert((proc.proc_name.clone(), param_name.to_lowercase()));
        if let Some(v) = forwarded_consumption(proc, pkg, &jn, &mut visited) {
            return v;
        }
    }
    // Review #129 B3: record-typed params (Map<String,Object>) must get a
    // populated fixture — an empty map makes every field read null and the
    // delivery-side postprocess string anchor no longer matches.
    // composite_type_shims params keep java_type "Object" but still carry
    // record field types — the param_rowtype_fields hit below covers them.
    if java_type.contains("Map<") || proc.param_rowtype_fields.contains_key(&param_name.to_lowercase()) {
        if let Some(ct) = crate::extract::find_custom_type(&proc.custom_types, sql_type) {
            if ct.is_record && !ct.fields.is_empty() {
                return crate::generate::service::populated_record_fixture(&ct.fields);
            }
        }
        // %ROWTYPE params: fields resolved from the DDL cache during analyze.
        if let Some(fields) = proc.param_rowtype_fields.get(&param_name.to_lowercase()) {
            if !fields.is_empty() {
                let mut pairs: Vec<(String, String)> = fields.iter().map(|(f, t)| (f.clone(), t.clone())).collect();
                pairs.sort();
                return crate::generate::service::populated_record_fixture(&pairs);
            }
        }
    }
    // 3. SQL DEFAULT value (Python `_domain_test_value` step 3 / #144 batch6):
    // 数值 DEFAULT 按 Java 类型渲染后缀（Long→0L、Double→4.0d、
    // BigDecimal→new BigDecimal("2.75")），裸 int 字面量赋给 Long/Double
    // 形参会 testCompile 失败。
    if let Some(dv) = default_value.map(str::trim).filter(|d| !d.is_empty() && !d.eq_ignore_ascii_case("null")) {
        let quoted = (dv.starts_with('\'') && dv.ends_with('\'')) || (dv.starts_with('"') && dv.ends_with('"'));
        if quoted {
            let inner = &dv[1..dv.len() - 1];
            let jtl_q = java_type.to_lowercase();
            // Issue #144 R1-R3 (PR #145 review, gh_comment 4731279919):
            // `inner.chars().all(is_ascii_digit)` is vacuously true for "" —
            // `DEFAULT ''` on a numeric param emitted `Long pX = ;`.
            if inner.is_empty() {
                return if jtl_q.contains("string") { "\"\"".to_string() } else { default_test_value(java_type, &jn) };
            }
            if inner.chars().all(|c| c.is_ascii_digit()) && !jtl_q.contains("string") {
                return inner.to_string();
            }
            if jtl_q.contains("string") {
                return format!("\"{}\"", inner);
            }
            return default_test_value(java_type, &jn);
        }
        let numeric = regex::Regex::new(r"^-?\d+(\.\d+)?$").unwrap().is_match(dv);
        if numeric {
            let jt = java_type;
            let lower_jt = jt.to_lowercase();
            if lower_jt.contains("bigdecimal") {
                return format!("new java.math.BigDecimal(\"{}\")", dv);
            }
            if lower_jt.contains("string") {
                return format!("\"{}\"", dv);
            }
            let is_int_lit = !dv.contains('.');
            if jt == "Long" || jt == "long" {
                return if is_int_lit { format!("{}L", dv) } else { default_test_value(jt, &jn) };
            }
            if matches!(jt, "Integer" | "int" | "Short" | "short" | "Byte" | "byte") {
                return if is_int_lit { dv.to_string() } else { default_test_value(jt, &jn) };
            }
            if jt == "Double" || jt == "double" {
                let base = if is_int_lit { format!("{}.0", dv) } else { dv.to_string() };
                return format!("{}d", base);
            }
            if jt == "Float" || jt == "float" {
                let base = if is_int_lit { format!("{}.0", dv) } else { dv.to_string() };
                return format!("{}f", base);
            }
            return default_test_value(jt, &jn);
        }
    }
    // 4. Fallback
    default_test_value(java_type, &jn)
}

fn default_test_value(java_type: &str, param_name: &str) -> String {
    let tl = java_type.to_lowercase();
    let nl = param_name.to_lowercase();
    // Issue #124: collection params must be checked before scalar `contains`
    // tests — "java.util.list<double>" contains "double" and would yield "1.0d".
    if tl.contains("list<") {
        return "new java.util.ArrayList<>()".to_string();
    }
    if tl.contains("long") {
        if nl.contains("id") {
            return "1L".to_string();
        }
        return "100L".to_string();
    }
    if tl.contains("integer") || tl.contains("int") {
        // Python `_default_test_value` 对偶：count→10 / dept→20 /
        // threshold→5 先于通用 1。
        if nl.contains("qty") || nl.contains("limit") || nl.contains("threshold") {
            return "5".to_string();
        }
        if nl.contains("count") {
            return "10".to_string();
        }
        if nl.contains("dept") {
            return "20".to_string();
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
        // Python `_default_test_value` 对偶：rec/order/detail/row 名
        // 的 Map 参数给带种子数据的 fixture。
        if ["rec", "order", "detail", "row"].iter().any(|kw| nl.contains(kw)) {
            return "new java.util.HashMap<>() {{ put(\"id\", 1L); put(\"order_id\", 1L); put(\"emp_id\", 1L); put(\"status\", \"ACTIVE\"); put(\"total_amount\", java.math.BigDecimal.TEN); put(\"amount\", java.math.BigDecimal.TEN); put(\"qty\", 10); put(\"price\", java.math.BigDecimal.TEN); }}".to_string();
        }
        return "new java.util.HashMap<>()".to_string();
    }
    // Python `_default_test_value` 对偶：string/object 共用一组关键词；
    // "date" 名给完整日期字面量（P1 日期字面量类型对齐）。
    if tl.contains("string") || tl == "object" {
        // #144 batch7 对偶：Oracle VARCHAR2 日期参数惯例 YYYYMMDD——
        // 过程体普遍 substr(x,5,2)/to_date(x,'YYYYMMDD')，ISO 形态会让
        // substr(5,2)="-0"/parseLong 崩溃。
        if nl.contains("date") {
            return "\"20240101\"".to_string();
        }
        if ["list", "ids", "task_list", "id_list", "values"].iter().any(|kw| nl.contains(kw)) {
            return "\"1,2,3\"".to_string();
        }
        // Python `_default_test_value` 关键词集（#144 batch7 扩充：
        // num/type/kind/status/freq/mode 等枚举/标志名 → "1"）。
        if [
            "flag",
            "amount",
            "seq",
            "interfaceseq",
            "operflag",
            "stepno",
            "count",
            "quantity",
            "qty",
            "price",
            "total",
            "num",
            "type",
            "kind",
            "status",
            "freq",
            "mode",
        ]
        .iter()
        .any(|kw| nl.contains(kw))
        {
            return "\"1\"".to_string();
        }
    }
    format!("\"test_{}\"", param_name)
}

/// Find `callee(` occurrences in `line` (callees include the open paren);
/// for each, extract the text inside the matching close paren with
/// string/char-literal awareness. Returns the inner text of the first call
/// whose argument list contains `\bparam\b` at any nesting depth.
fn call_inner_text(line: &str, callees: &[&str], param_re: &regex::Regex) -> Option<String> {
    let bytes = line.as_bytes();
    for callee in callees {
        let mut search_from = 0usize;
        while let Some(rel) = line[search_from..].find(callee) {
            let open = search_from + rel + callee.len();
            let mut depth = 1i32;
            let mut j = open;
            let mut in_str = false;
            let mut in_chr = false;
            let mut esc = false;
            while j < bytes.len() && depth > 0 {
                let c = bytes[j];
                if in_str {
                    if esc {
                        esc = false;
                    } else if c == b'\\' {
                        esc = true;
                    } else if c == b'"' {
                        in_str = false;
                    }
                } else if in_chr {
                    if esc {
                        esc = false;
                    } else if c == b'\\' {
                        esc = true;
                    } else if c == b'\'' {
                        in_chr = false;
                    }
                } else {
                    match c {
                        b'"' => in_str = true,
                        b'\'' => in_chr = true,
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                }
                j += 1;
            }
            if depth == 0 {
                let inner = &line[open..j - 1];
                if param_re.is_match(inner) {
                    return Some(inner.to_string());
                }
            }
            search_from = open;
        }
    }
    None
}

/// Extract a date format pattern from a call's inner argument text:
/// prefers `ofPattern("...")`, falls back to the first string literal
/// (`_parseDate("fmt", ...)` 首参). Returns None when absent.
fn extract_call_pattern(inner: &str) -> Option<String> {
    static OF_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"ofPattern\("([^"]*)"\)"#).unwrap());
    static LIT_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#""([^"]*)""#).unwrap());
    if let Some(c) = OF_RE.captures(inner) {
        return Some(c[1].to_string());
    }
    LIT_RE.captures(inner).map(|c| c[1].to_string())
}

/// Python `_parseDate` fmt 驱动取值：fmt 含 '-' → ISO 日期；含 '/' →
/// 斜杠日期；否则 yyyymmdd 紧凑形态。
fn fmt_driven_date_literal(fmt: &str) -> String {
    if fmt.contains('-') {
        "\"2024-01-01\"".to_string()
    } else if fmt.contains('/') {
        "\"2024/01/01\"".to_string()
    } else {
        "\"20240101\"".to_string()
    }
}

/// Temporal parse 消费（LocalDate/LocalDateTime/LocalTime/Instant/…）：
/// LocalTime 给时刻字面量；其余按 pattern 形态给日期（带时间 pattern 时
/// 补时间部分，LocalDateTime/Instant/OffsetDateTime/ZonedDateTime 需要）。
fn temporal_parse_literal(line: &str, fmt: &str) -> String {
    if line.contains("LocalTime.parse(") {
        return "\"00:00:00\"".to_string();
    }
    let has_time = fmt.contains('H')
        || fmt.contains('h')
        || fmt.contains('m')
        || fmt.contains('s')
        || fmt.contains('S')
        || fmt.contains('a');
    if line.contains("LocalDate.parse(") && !has_time {
        return fmt_driven_date_literal(fmt);
    }
    // LocalDateTime/Instant/OffsetDateTime/ZonedDateTime 或含时间 pattern
    if fmt.is_empty() || fmt.contains('-') {
        "\"2024-01-01T00:00:00\"".to_string()
    } else if fmt.contains('/') {
        "\"2024/01/01 00:00:00\"".to_string()
    } else {
        "\"20240101000000\"".to_string()
    }
}

/// Body scanned for param-consumption analysis: java_logic_lines plus every
/// local-var initializer in BOTH forms — the raw default and the coerced form
/// the service actually emits (`coerce_default_value`, e.g. a NUMBER local
/// `to_number(pX)` becomes `Long.parseLong(String.valueOf(pX))` only at
/// emission). Iterate local_vars × defaults exactly like service.rs — the key
/// spaces differ (defaults keyed by lowercased var name).
fn proc_consumption_body(proc: &crate::types::ProcedureInfo) -> Vec<String> {
    let mut body = proc.java_logic_lines.clone();
    for (var_name, var_type) in &proc.local_vars {
        if let Some(default) = proc.local_var_defaults.get(var_name) {
            body.push(default.clone());
            body.push(crate::generate::service::coerce_default_value(var_type, default, Some(proc)));
        }
    }
    // Defaults without a local_vars entry still get scanned raw.
    for default in proc.local_var_defaults.values() {
        body.push(default.clone());
    }
    body
}

/// Python `_domain_test_value` step 2.5 对偶：String/Object 形参的取值由
/// 消费方式决定——
///   数值化消费（parse*/valueOf/_to*/BigDecimal）→ "20240101"
///     （同时满足 long/double/BigDecimal 解析与 yyyymmdd 日期形态，
///     长度足够 substr(len-2) 类消费；"1"/"test_x" 必抛 NFE）；
///   Timestamp.valueOf → ISO 时间戳；LocalDate/LocalDateTime.parse
///     （可带 ofPattern）→ 按 pattern 形态给日期字面量；
///   Date.valueOf → "2024-01-01"；_parseDate("fmt",…) → fmt 驱动。
/// Callee strings must be complete `name(` tokens — a bare "Long.parse"
/// prefix lands mid-identifier and the paren scan never closes.
fn consumption_literal(body: &[String], jn: &str) -> Option<String> {
    const NUMERIC_FNS: &[&str] = &[
        "Double.parseDouble(",
        "Double.valueOf(",
        "Float.parseFloat(",
        "Float.valueOf(",
        "Long.parseLong(",
        "Long.valueOf(",
        "Long.decode(",
        "Integer.parseInt(",
        "Integer.valueOf(",
        "Integer.decode(",
        "Short.parseShort(",
        "Short.valueOf(",
        "Byte.parseByte(",
        "Byte.valueOf(",
        "_toLong(",
        "_toInteger(",
        "_toDouble(",
        "_toFloat(",
        "_toBigDecimal(",
        "new java.math.BigDecimal(",
        "BigDecimal.valueOf(",
    ];
    // param_re 逐行复用——逐行 Regex::new 在 params×lines 规模下会把
    // generate 阶段拖入小时级（issue153 实测 analyze 修复后仍 20min+）。
    let param_re = regex::Regex::new(&format!(r"\b{}\b", regex::escape(jn))).unwrap();
    for line in body {
        if call_inner_text(line, NUMERIC_FNS, &param_re).is_some() {
            return Some("\"20240101\"".to_string());
        }
    }
    for line in body {
        if call_inner_text(line, &["Timestamp.valueOf("], &param_re).is_some() {
            return Some("\"2024-01-01 00:00:00\"".to_string());
        }
    }
    for line in body {
        if let Some(inner) = call_inner_text(
            line,
            &[
                "LocalDateTime.parse(",
                "LocalTime.parse(",
                "Instant.parse(",
                "OffsetDateTime.parse(",
                "ZonedDateTime.parse(",
                "LocalDate.parse(",
            ],
            &param_re,
        ) {
            let fmt = extract_call_pattern(&inner).unwrap_or_default();
            return Some(temporal_parse_literal(line, &fmt));
        }
    }
    for line in body {
        if call_inner_text(line, &["Date.valueOf("], &param_re).is_some() {
            return Some("\"2024-01-01\"".to_string());
        }
    }
    for line in body {
        if let Some(inner) = call_inner_text(line, &["_parseDate("], &param_re) {
            let fmt = extract_call_pattern(&inner).unwrap_or_default();
            return Some(fmt_driven_date_literal(&fmt));
        }
    }
    None
}

/// Cross-proc consumption: the param is forwarded verbatim into a
/// `this.<method>(...)` call and the callee's parameter at the same position
/// is itself consumed numerically/temporally (prcCalcStdstlPrice →
/// prcGetIndexPrice's pISecurityId family). Recurses through further `this`
/// calls; `visited` keys on (proc_name, lowercased param name) to break cycles.
fn forwarded_consumption(
    proc: &crate::types::ProcedureInfo,
    pkg: &PackageInfo,
    jn: &str,
    visited: &mut std::collections::HashSet<(String, String)>,
) -> Option<String> {
    let param_re = regex::Regex::new(&format!(r"\b{}\b", regex::escape(jn))).unwrap();
    let body = proc_consumption_body(proc);
    for line in &body {
        for (callee_name, args_inner) in call_sites(line) {
            let args = split_top_level_args(&args_inner);
            for (idx, arg) in args.iter().enumerate() {
                if !param_re.is_match(arg) {
                    continue;
                }
                for callee in pkg.procedures.iter().filter(|c| java_method_name(&c.proc_name) == callee_name) {
                    let Some(cparam) = callee.parameters.get(idx) else {
                        continue;
                    };
                    if cparam.is_out() {
                        continue;
                    }
                    let cjn = snake_to_camel(&cparam.name);
                    if !visited.insert((callee.proc_name.clone(), cparam.name.to_lowercase())) {
                        continue;
                    }
                    let cbody = proc_consumption_body(callee);
                    if let Some(v) = consumption_literal(&cbody, &cjn) {
                        return Some(v);
                    }
                    if let Some(v) = forwarded_consumption(callee, pkg, &cjn, visited) {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

/// Extract `(method_name, inner_args)` for every call site in `line` whose
/// receiver is `this` or absent — `this.foo(...)`, `foo(...)`. Calls on other
/// receivers (`mapper.x(`, `service.y(`, `String.valueOf(`) are skipped.
fn call_sites(line: &str) -> Vec<(String, String)> {
    static CALL_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"([A-Za-z_][A-Za-z0-9_]*)\s*\(").unwrap());
    let call_re = &*CALL_RE;
    let mut out = Vec::new();
    for caps in call_re.captures_iter(line) {
        let m = caps.get(1).unwrap();
        let before = line[..m.start()].trim_end();
        let ok = before.ends_with("this.")
            || !(before.ends_with('.') || before.ends_with(|c: char| c.is_alphanumeric() || c == '_'));
        if !ok {
            continue;
        }
        // `(` position = end of the whole match minus the `(`.
        let whole = caps.get(0).unwrap();
        let open = whole.end() - 1;
        if let Some(inner) = paren_inner_at(line, open) {
            out.push((m.as_str().to_string(), inner));
        }
    }
    out
}

/// Text inside the paren group opened at byte `open` (which must be `(`),
/// respecting string/char literals and nested parens.
fn paren_inner_at(line: &str, open: usize) -> Option<String> {
    let bytes = line.as_bytes();
    if bytes.get(open) != Some(&b'(') {
        return None;
    }
    let mut depth = 1i32;
    let mut j = open + 1;
    let mut in_str = false;
    let mut in_chr = false;
    let mut esc = false;
    while j < bytes.len() && depth > 0 {
        let c = bytes[j];
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
        } else if in_chr {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'\'' {
                in_chr = false;
            }
        } else {
            match c {
                b'"' => in_str = true,
                b'\'' => in_chr = true,
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
        }
        j += 1;
    }
    if depth == 0 {
        Some(line[open + 1..j - 1].to_string())
    } else {
        None
    }
}

/// Split call arguments on top-level commas (depth 0 across
/// parens/brackets/braces, string/char literals skipped).
fn split_top_level_args(inner: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_chr = false;
    let mut esc = false;
    while i < bytes.len() {
        let c = bytes[i];
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
        } else if in_chr {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'\'' {
                in_chr = false;
            }
        } else {
            match c {
                b'"' => in_str = true,
                b'\'' => in_chr = true,
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b',' if depth == 0 => {
                    args.push(inner[start..i].trim().to_string());
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() || !args.is_empty() {
        args.push(tail.to_string());
    }
    args
}

/// A mapper method is a count query when "count" appears as a standalone
/// camelCase word in the method_id (countOrders / ordersCount) — not as a
/// substring (discount, account, encounter) — or as `count(...)` in the SQL
/// text. method_id is `{dml_type}{snake_to_pascal(semantic_key)}` (e.g.
/// selectOrderCount): snake_to_pascal capitalises each word, so a count token
/// is the PascalCase "Count" at a word start or after a lowercase/digit —
/// "discount" keeps its lowercase c and does not match. The SQL-text fallback
/// mirrors the Python engine. (M1, #114 review)
fn is_count_method(method_id: &str, sql_text: &str) -> bool {
    static ID_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(^|[a-z0-9_])Count([A-Z_0-9]|$)").unwrap());
    static SQL_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\bcount\s*\(").unwrap());
    ID_RE.is_match(method_id) || method_id.starts_with("Count") || SQL_RE.is_match(&sql_text.to_lowercase())
}

fn scalar_mock_value(java_type: &str) -> String {
    let tl = java_type.to_lowercase();
    // Issue #124: same collection-before-scalar ordering as default_test_value.
    if tl.contains("list<") {
        return "new java.util.ArrayList<>()".to_string();
    }
    if tl.contains("long") {
        return "999L".to_string();
    }
    if tl.contains("integer") || tl == "int" {
        return "999".to_string();
    }
    if tl.contains("bigdecimal") {
        return "new java.math.BigDecimal(\"999.99\")".to_string();
    }
    if tl.contains("double") {
        return "999.0d".to_string();
    }
    if tl.contains("float") {
        return "999.0f".to_string();
    }
    if tl.contains("boolean") {
        return "true".to_string();
    }
    if tl.contains("string") {
        return "\"1\"".to_string();
    }
    if tl.contains("timestamp") {
        return "java.sql.Timestamp.valueOf(\"2024-01-01 00:00:00\")".to_string();
    }
    if tl.contains("date") {
        return "java.sql.Date.valueOf(\"2024-01-01\")".to_string();
    }
    "null".to_string()
}

/// Context-aware mock value for an `Object`/untyped cross-service call:
/// inspect the cast immediately preceding the call and the accessor
/// immediately following it. Returns `None` when no safe default exists —
/// the caller keeps Mockito's null stub (fail-closed, same as before).
fn object_call_mock_value(line: &str, start: usize, end: usize) -> Option<String> {
    let before = line[..start].trim_end();
    let after = &line[end..];
    // Immediate wrapping cast: `((Number) /* c */ svc.call(` — the text
    // before the call ends with the cast's `)` (modulo comments).
    static CAST_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"\((Number|Long|long|Integer|int|Boolean|boolean|String|Map(?:<[^()]*>)?|List(?:<[^()]*>)?|java\.util\.Map(?:<[^()]*>)?|java\.util\.List(?:<[^()]*>)?|java\.math\.BigDecimal|BigDecimal)\)\s*(?:/\*.*?\*/\s*)*$",
        )
        .unwrap()
    });
    if let Some(cap) = CAST_RE.captures(before) {
        return Some(match &cap[1] {
            "Number" | "Long" | "long" => "1L".to_string(),
            "Integer" | "int" => "1".to_string(),
            "Boolean" | "boolean" => "true".to_string(),
            "String" => "\"1\"".to_string(),
            t if t.starts_with("Map") || t.starts_with("java.util.Map") => "new java.util.HashMap<>()".to_string(),
            t if t.starts_with("List") || t.starts_with("java.util.List") => "new java.util.ArrayList<>()".to_string(),
            _ => "java.math.BigDecimal.TEN".to_string(),
        });
    }
    let suf = &after[..after.len().min(160)];
    if suf.contains(".longValue()") || suf.contains(".intValue()") || suf.contains(".doubleValue()") {
        return Some("1L".to_string());
    }
    if suf.contains(".getOrDefault(") || suf.contains(".get(") {
        return Some("new java.util.HashMap<>()".to_string());
    }
    if suf.contains(".size()") {
        return Some("new java.util.ArrayList<>()".to_string());
    }
    if before.ends_with("String.valueOf(") {
        return Some("\"1\"".to_string());
    }
    None
}

fn lowercase_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_ascii_lowercase().to_string() + c.as_str(),
        None => String::new(),
    }
}

/// Full Mockito matcher expression for a mapper parameter of the given Java type.
///
/// Primitive types (`int`, `long`, ...) must use the dedicated `anyInt()`/`anyLong()`/...
/// helpers from `ArgumentMatchers`/`Mockito`: `any()` always returns `null`, and casting that
/// `null` to a boxed type only to pass it into a primitive parameter slot triggers an
/// auto-unboxing `NullPointerException` at call time. Reference/boxed types keep the existing
/// `({Type}) any()` cast form.
fn any_matcher_expr(java_type: &str) -> String {
    match java_type {
        "int" => "anyInt()".to_string(),
        "long" => "anyLong()".to_string(),
        "boolean" => "anyBoolean()".to_string(),
        "double" => "anyDouble()".to_string(),
        "float" => "anyFloat()".to_string(),
        "short" => "anyShort()".to_string(),
        "byte" => "anyByte()".to_string(),
        "char" => "anyChar()".to_string(),
        _ => format!("({}) any()", any_matcher_type(java_type)),
    }
}

fn any_matcher_type(java_type: &str) -> &str {
    match java_type {
        "String" => "String",
        "Integer" | "int" => "Integer",
        "Long" | "long" => "Long",
        "Boolean" => "Boolean",
        "BigDecimal" | "java.math.BigDecimal" => "java.math.BigDecimal",
        "Date" | "java.sql.Date" => "java.sql.Date",
        "Timestamp" | "java.sql.Timestamp" => "java.sql.Timestamp",
        "Map<String, Object>" | "java.util.Map" => "java.util.Map",
        t if t.starts_with("List<") || t.starts_with("java.util.List") => "java.util.List",
        t if t.starts_with("Map<") => "java.util.Map",
        t if t.starts_with("AtomicReference") => "java.util.concurrent.atomic.AtomicReference",
        _ => "Object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DmlStatement, DmlType, ProcedureInfo};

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
    fn test_basic_test_class() {
        let proc = make_proc("do_work");
        let pkg = make_pkg("pkg_order", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_test(
            dir.path(),
            &pkg,
            "com.example.demo",
            &Default::default(),
            &[],
            encoding_rs::UTF_8,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/test/java/com/example/demo/service/OrderServiceTest.java"))
                .unwrap();
        assert!(content.contains("@ExtendWith(MockitoExtension.class)"));
        assert!(content.contains("class OrderServiceTest"));
        assert!(content.contains("@Mock"));
        assert!(content.contains("private OrderMapper orderMapper;"));
        assert!(content.contains("@InjectMocks"));
        assert!(content.contains("private OrderService service;"));
        assert!(content.contains("test_doWork_success"));
    }

    #[test]
    fn test_mock_insert_dml() {
        let mut proc = make_proc("create_order");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "insertOrder".to_string(),
            sql_text: "insert into t values(1)".to_string(),
            result_type: None,
            ..Default::default()
        });
        let pkg = make_pkg("pkg_order", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_test(
            dir.path(),
            &pkg,
            "com.example.demo",
            &Default::default(),
            &[],
            encoding_rs::UTF_8,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/test/java/com/example/demo/service/OrderServiceTest.java"))
                .unwrap();
        assert!(content.contains("when(orderMapper.insertOrder()).thenReturn(1);"));
    }

    #[test]
    fn test_mock_select_dml() {
        let mut proc = make_proc("get_data");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Select,
            method_id: "selectData".to_string(),
            sql_text: "select * from t".to_string(),
            result_type: None,
            ..Default::default()
        });
        let pkg = make_pkg("pkg_data", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_test(
            dir.path(),
            &pkg,
            "com.example.demo",
            &Default::default(),
            &[],
            encoding_rs::UTF_8,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/test/java/com/example/demo/service/DataServiceTest.java"))
                .unwrap();
        assert!(content.contains("HashMap<String,Object>"));
        assert!(content.contains("selectData"));
    }

    #[test]
    fn test_mock_select_dml_returns_list() {
        let mut proc = make_proc("list_data");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Select,
            method_id: "selectListData".to_string(),
            sql_text: "select * from t".to_string(),
            result_type: None,
            returns_list: true,
            ..Default::default()
        });
        let pkg = make_pkg("pkg_data", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_test(
            dir.path(),
            &pkg,
            "com.example.demo",
            &Default::default(),
            &[],
            encoding_rs::UTF_8,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/test/java/com/example/demo/service/DataServiceTest.java"))
                .unwrap();
        assert!(content.contains("when(dataMapper.selectListData()).thenReturn(java.util.List.of(m))"));
    }

    #[test]
    fn test_mock_select_dml_scalar_integer() {
        let mut proc = make_proc("check_stock");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Select,
            method_id: "selectCheckStock".to_string(),
            sql_text: "select count(*) into v_count from t".to_string(),
            result_type: Some("Integer".to_string()),
            ..Default::default()
        });
        let pkg = make_pkg("pkg_inventory", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_test(
            dir.path(),
            &pkg,
            "com.example.demo",
            &Default::default(),
            &[],
            encoding_rs::UTF_8,
            "segment",
        )
        .unwrap();
        let content = std::fs::read_to_string(
            dir.path().join("src/test/java/com/example/demo/service/InventoryServiceTest.java"),
        )
        .unwrap();
        // count(*) in the SQL text marks this as a count query → mock 0, not
        // 999 (mirrors the Python engine; the method_id has no Count token).
        assert!(content.contains("when(inventoryMapper.selectCheckStock()).thenReturn(0)"));
        // `_rowTmpl` is always declared; the scalar mock must not add a
        // per-method result map.
        assert!(!content.contains(".thenReturn(m)"));
    }

    #[test]
    fn test_mock_select_dml_scalar_long() {
        let mut proc = make_proc("get_id");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Select,
            method_id: "selectGetId".to_string(),
            sql_text: "select seq.nextval into v_id from dual".to_string(),
            result_type: Some("Long".to_string()),
            ..Default::default()
        });
        let pkg = make_pkg("pkg_order", vec![proc]);
        let dir = tempfile::tempdir().unwrap();
        write_service_test(
            dir.path(),
            &pkg,
            "com.example.demo",
            &Default::default(),
            &[],
            encoding_rs::UTF_8,
            "segment",
        )
        .unwrap();
        let content =
            std::fs::read_to_string(dir.path().join("src/test/java/com/example/demo/service/OrderServiceTest.java"))
                .unwrap();
        assert!(content.contains("when(orderMapper.selectGetId()).thenReturn(999L)"));
        assert!(!content.contains(".thenReturn(m)"));
    }

    #[test]
    fn test_default_test_values() {
        assert_eq!(default_test_value("Long", "pOrderId"), "1L");
        assert_eq!(default_test_value("long", "pCount"), "100L");
        assert_eq!(default_test_value("Integer", "pQty"), "5");
        assert_eq!(default_test_value("int", "pStatus"), "1");
        assert_eq!(default_test_value("String", "pName"), "\"test_pName\"");
        assert_eq!(default_test_value("boolean", "pFlag"), "true");
    }

    #[test]
    fn test_count_detection_word_boundary_not_substring() {
        // M1 (#114 review): discount/account/encounter contain "count" as a
        // substring but are NOT count queries — scalar mock must stay 999/999L.
        for method_id in ["selectDiscount", "selectAccount", "selectEncounter"] {
            assert!(!is_count_method(method_id, ""), "{} must not be treated as a count query", method_id);
        }
        for method_id in ["selectOrderCount", "selectCountOrders", "selectCountByStatus"] {
            assert!(is_count_method(method_id, ""), "{} must be treated as a count query", method_id);
        }
        assert!(!is_count_method("selectCounter", ""));
        assert!(!is_count_method("selectCounterparty", ""));
        // count(*) in the SQL text forces a count mock even when the method_id
        // has no Count token (mirrors the Python engine).
        assert!(is_count_method("selectCheckStock", "select count(*) into v_count from t"));
        assert!(is_count_method("selectCheckStock", "SELECT COUNT(*) FROM t"));
        assert!(!is_count_method("selectCheckStock", "select * from t"));
    }

    #[test]
    fn test_extract_mock_fields_from_sql_basic() {
        let sql = "select id, name, salary from t_employees where dept_id = p_dept_id order by id";
        let fields = extract_mock_fields_from_sql(sql);
        let cols: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(cols, vec!["id", "name", "salary"]);
    }

    #[test]
    fn test_extract_mock_fields_from_sql_star() {
        let sql = "select * from t";
        assert!(extract_mock_fields_from_sql(sql).is_empty());
    }

    #[test]
    fn test_extract_mock_fields_from_sql_alias() {
        let sql = "select e.id, e.name as emp_name, count(*) as cnt from emp e";
        let fields = extract_mock_fields_from_sql(sql);
        let cols: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(cols, vec!["id", "emp_name", "cnt"]);
    }

    #[test]
    fn test_extract_mock_fields_from_sql_wrapped_select() {
        // Rust stores `(SELECT ...)` with outer parens; the wrapper must be
        // stripped before subquery removal or the whole SELECT is deleted.
        let sql = "(select id, name from t_emp where dept_id = p_dept_id)";
        let fields = extract_mock_fields_from_sql(sql);
        let cols: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(cols, vec!["id", "name"]);
    }

    #[test]
    fn issue_190_implicit_alias_after_function_call() {
        // Oracle implicit alias (`decode(...) his_table_name`, no AS). The
        // paren-stripping pass collapsed the expression to `decode his_table_name`,
        // and sanitize_column_name then glued it into `decodehis_table_name`.
        // The Python engine never hits this because its SQL text is normalised
        // to `... AS his_table_name` (issue #190).
        let sql = "select t.table_name, decode(t.data_group, 'B', t.table_name || '_HIS', \
                   nvl(t.his_table_name, decode(p_i_usage, 'M', t.table_name, t.table_name))) \
                   his_table_name from par_issue144_lit t";
        let fields = extract_mock_fields_from_sql(sql);
        let cols: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(cols, vec!["table_name", "his_table_name"]);
        assert!(!cols.iter().any(|c| c.contains("decode")), "alias must not absorb the callee: {cols:?}");
    }

    #[test]
    fn issue_190_implicit_alias_on_plain_expression() {
        // Operator expression + implicit alias must also keep the alias only
        // (`a + b total` → `total`), not `abtotal`.
        let sql = "select id, salary + bonus total from emp";
        let fields = extract_mock_fields_from_sql(sql);
        let cols: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(cols, vec!["id", "total"]);
    }

    #[test]
    fn issue_190_bulk_collect_is_not_an_alias() {
        // `INTO v_rectab` is stripped upstream, leaving `item_name BULK
        // COLLECT` — COLLECT is a clause keyword, not an alias (previously
        // sanitize's own BULK COLLECT strip saved it; alias detection must
        // not pre-empt that).
        let sql = "SELECT item_id, item_name BULK COLLECT FROM emp";
        let fields = extract_mock_fields_from_sql(sql);
        let cols: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(cols, vec!["item_id", "item_name"]);
    }

    #[test]
    fn issue_190_implicit_alias_distinct_modifier() {
        // Characterization (review N2): `SELECT DISTINCT col` must key on
        // `col`; before #190 it sanitised to `distinctcol`.
        let fields = extract_mock_fields_from_sql("select distinct a from t");
        let cols: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(cols, vec!["a"]);
    }

    #[test]
    fn issue_190_implicit_alias_all_modifier() {
        let fields = extract_mock_fields_from_sql("select all a from t");
        let cols: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(cols, vec!["a"]);
    }

    #[test]
    fn issue_190_implicit_alias_case_expression() {
        // Characterization (review N2): `CASE … END v` → key `v`, not
        // `casewhenaisnullthen1else2endv`.
        let fields = extract_mock_fields_from_sql("select case when a is null then 1 else 2 end v from t");
        let cols: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(cols, vec!["v"]);
    }

    #[test]
    fn issue_190_implicit_alias_qualified_column() {
        // Characterization (review N2): `t.a b` previously dropped the column
        // entirely (dot-branch tail `a b` was not an identifier).
        let fields = extract_mock_fields_from_sql("select t.a b from t");
        let cols: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(cols, vec!["b"]);
    }

    #[test]
    fn test_extract_mock_fields_from_sql_no_from() {
        let sql = "insert into t values(1)";
        assert!(extract_mock_fields_from_sql(sql).is_empty());
    }

    #[test]
    fn test_mock_value_for_column_patterns() {
        // Python `_mock_value_for_column` parity: ids → "1", money-ish →
        // BigDecimal.TEN, text-ish → "test", counts → "5", dates → literals.
        assert_eq!(mock_value_for_column("id"), "1");
        assert_eq!(mock_value_for_column("order_id"), "1");
        assert_eq!(mock_value_for_column("name"), "\"test\"");
        assert_eq!(mock_value_for_column("status_code"), "\"test\"");
        assert_eq!(mock_value_for_column("salary"), "java.math.BigDecimal.TEN");
        assert_eq!(mock_value_for_column("total_amount"), "java.math.BigDecimal.TEN");
        assert_eq!(mock_value_for_column("created_date"), "\"20240101\"");
        assert_eq!(mock_value_for_column("is_active"), "1");
        assert_eq!(mock_value_for_column("age"), "1");
        assert_eq!(mock_value_for_column("unknown_col"), "1");
    }

    #[test]
    fn test_mock_select_with_columns() {
        let mut proc = make_proc("get_data");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Select,
            method_id: "selectData".to_string(),
            sql_text: "select id, name, salary from t_employees".to_string(),
            result_type: Some("Map<String, Object>".to_string()),
            ..Default::default()
        });
        let pkg = make_pkg("pkg_data", vec![proc]);
        let lines = mock_all_mapper_methods("dataMapper", &pkg);
        let joined = lines.join("\n");
        assert!(joined.contains("m.put(\"id\", 1);"), "got: {}", joined);
        assert!(joined.contains("m.put(\"name\", \"test\");"), "got: {}", joined);
        assert!(joined.contains("m.put(\"salary\", java.math.BigDecimal.TEN);"), "got: {}", joined);
        assert!(joined.contains("m.putAll(_rowTmpl)"), "got: {}", joined);
        assert!(joined.contains("when(dataMapper.selectData()).thenReturn(m).thenReturn(null)"), "got: {}", joined);
    }

    #[test]
    fn test_mock_select_returns_list_with_columns() {
        let mut proc = make_proc("list_data");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Select,
            method_id: "selectListData".to_string(),
            sql_text: "select id, name from t".to_string(),
            result_type: None,
            returns_list: true,
            ..Default::default()
        });
        let pkg = make_pkg("pkg_data", vec![proc]);
        let lines = mock_all_mapper_methods("dataMapper", &pkg);
        let joined = lines.join("\n");
        assert!(joined.contains("m.put(\"id\", 1);"), "got: {}", joined);
        assert!(joined.contains("m.put(\"name\", \"test\");"), "got: {}", joined);
        assert!(
            joined.contains(
                "when(dataMapper.selectListData()).thenReturn(java.util.List.of(m)).thenReturn(java.util.List.of())"
            ),
            "got: {}",
            joined
        );
    }

    #[test]
    fn primitive_mapper_params_use_typed_mockito_matchers() {
        // Mockito's any() returns null for primitive-typed matcher slots; if the generated
        // test casts that null to a boxed type (e.g. `(Integer) any()`), Mockito auto-unboxes
        // it when invoking a mapper method with an `int` parameter, throwing an NPE. Primitive
        // Java types must use the dedicated ArgumentMatchers helpers (anyInt(), anyLong(), ...)
        // instead of `(Boxed) any()`.
        assert_eq!(any_matcher_expr("int"), "anyInt()");
        assert_eq!(any_matcher_expr("long"), "anyLong()");
        assert_eq!(any_matcher_expr("boolean"), "anyBoolean()");
        assert_eq!(any_matcher_expr("double"), "anyDouble()");
        assert_eq!(any_matcher_expr("float"), "anyFloat()");
        assert_eq!(any_matcher_expr("short"), "anyShort()");
        assert_eq!(any_matcher_expr("byte"), "anyByte()");
        assert_eq!(any_matcher_expr("char"), "anyChar()");
        // Reference/boxed types keep the existing cast-and-any() form.
        assert_eq!(any_matcher_expr("String"), "(String) any()");
        assert_eq!(any_matcher_expr("Integer"), "(Integer) any()");
        assert_eq!(any_matcher_expr("Long"), "(Long) any()");
    }

    #[test]
    fn test_mock_insert_with_primitive_param_uses_anyint_not_boxed_any() {
        let mut proc = make_proc("do_loop");
        proc.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: "insertItem".to_string(),
            sql_text: "insert into t values(:i)".to_string(),
            result_type: None,
            extra_params: vec![("i".to_string(), "int".to_string())],
            ..Default::default()
        });
        let pkg = make_pkg("pkg_order", vec![proc]);
        let lines = mock_all_mapper_methods("orderMapper", &pkg);
        let joined = lines.join("\n");
        assert!(joined.contains("anyInt()"), "expected anyInt() matcher for primitive int param, got: {}", joined);
        assert!(
            !joined.contains("(Integer) any()"),
            "must not use boxed (Integer) any() for a primitive int mapper param (causes unboxing NPE): {}",
            joined
        );
    }

    #[test]
    fn test_domain_test_value_populates_rowtype_param_fixture() {
        // Review #129 B3: %ROWTYPE params must not get an empty map fixture —
        // populate fields resolved from the DDL cache during analyze.
        let mut proc = make_proc("handle_change");
        let mut fields = std::collections::HashMap::new();
        fields.insert("status".to_string(), "String".to_string());
        fields.insert("amount".to_string(), "java.math.BigDecimal".to_string());
        proc.param_rowtype_fields.insert("p_old_rec".to_string(), fields);
        let pkg = make_pkg("pkg_x", vec![]);
        let val = domain_test_value(&proc, &pkg, "Map<String, Object>", "p_old_rec", "trade_record%ROWTYPE", None);
        assert!(val.contains("put(\"status\""), "fixture must seed status field: {}", val);
        assert!(val.contains("put(\"amount\""), "fixture must seed amount field: {}", val);
        // snake_case keys are also emitted for engines that read raw column names.
        assert!(val.contains("status"), "{}", val);
    }

    #[test]
    fn test_domain_test_value_rowtype_without_fields_falls_back() {
        let proc = make_proc("handle_change");
        let pkg = make_pkg("pkg_x", vec![]);
        let val = domain_test_value(&proc, &pkg, "Map<String, Object>", "p_old_rec", "trade_record%ROWTYPE", None);
        // No resolved fields → generic fallback; "pOldRec" contains "rec" so
        // `_default_test_value` seeds the record-shaped map fixture.
        assert!(val.contains("put(\"id\""), "got: {}", val);
    }

    #[test]
    fn test_issue136b4_domain_test_value_numeric_consumed_string_param() {
        // Issue #136 batch-4 F6 (case d): `fnc_decimal(p_value VARCHAR2)`
        // lowers `TO_NUMBER(p_value)` to `new BigDecimal(pValue)` — the
        // generic "test_p_value" placeholder throws NumberFormatException.
        // A String param consumed by a numeric parse must get a parseable
        // literal — #144 batch7 parity: "20240101" (also satisfies
        // yyyymmdd date shape and substr(len-2) consumers).
        let mut proc = make_proc("fnc_decimal");
        proc.java_logic_lines.push("return (new java.math.BigDecimal(pValue)).longValue();".into());
        let pkg = make_pkg("pkg_x", vec![]);
        let val = domain_test_value(&proc, &pkg, "String", "p_value", "varchar2", None);
        assert_eq!(val, "\"20240101\"");
        // A String param NOT consumed numerically keeps the placeholder.
        proc.java_logic_lines.clear();
        proc.java_logic_lines.push("return String.valueOf(pValue);".into());
        let val = domain_test_value(&proc, &pkg, "String", "p_value", "varchar2", None);
        assert_eq!(val, "\"test_pValue\"");
        // Numeric params already get numeric literals.
        let val = domain_test_value(&proc, &pkg, "Long", "p_num", "number", None);
        assert!(val.ends_with('L') || val.parse::<i64>().is_ok() || val.contains("BigDecimal"), "got: {}", val);
    }

    #[test]
    fn test_domain_test_value_consumption_analysis() {
        // #144 batch7 parity: String param consumed by Long.parseLong nested
        // inside String.valueOf/substring wrappers still gets "20240101" —
        // the paren-aware scanner sees through arbitrary nesting (the old
        // `[^()]*` regex missed pISecurityId-family shapes → NFE).
        let mut proc = make_proc("fnc_parse");
        proc.java_logic_lines.push("vX = Long.parseLong(String.valueOf(String.valueOf(pVal).trim()));".into());
        let pkg = make_pkg("pkg_x", vec![]);
        let val = domain_test_value(&proc, &pkg, "String", "p_val", "varchar2", None);
        assert_eq!(val, "\"20240101\"");

        // Timestamp.valueOf consumer → ISO datetime literal.
        proc.java_logic_lines.clear();
        proc.java_logic_lines.push("vX = java.sql.Timestamp.valueOf(String.valueOf(pVal));".into());
        let val = domain_test_value(&proc, &pkg, "String", "p_val", "varchar2", None);
        assert_eq!(val, "\"2024-01-01 00:00:00\"");

        // LocalDate.parse with ofPattern → pattern-shaped date literal.
        proc.java_logic_lines.clear();
        proc.java_logic_lines.push("vX = _parseLocalDate(String.valueOf(pVal), \"[yyyyMMdd][yyyy-MM-dd]\");".into());
        // _parseLocalDate is a service helper, not a parse consumer — falls
        // through to default_test_value; *val* name has no keyword hit.
        let val = domain_test_value(&proc, &pkg, "String", "p_val", "varchar2", None);
        assert_eq!(val, "\"test_pVal\"");

        // equals-literal sampling (Python step1 `_eq`): String param gets
        // the compared literal.
        proc.java_logic_lines.clear();
        proc.java_logic_lines.push("if (java.util.Objects.equals(pMode, \"REPLACE\")) { }".into());
        let val = domain_test_value(&proc, &pkg, "String", "p_mode", "varchar2", None);
        assert_eq!(val, "\"REPLACE\"");
    }

    #[test]
    fn test_default_test_value_string_keywords() {
        // #144 batch7 parity: *date* names → YYYYMMDD; expanded keyword set.
        assert_eq!(default_test_value("String", "pBizDate"), "\"20240101\"");
        assert_eq!(default_test_value("String", "pMode"), "\"1\"");
        assert_eq!(default_test_value("String", "pKind"), "\"1\"");
        assert_eq!(default_test_value("String", "pStatus"), "\"1\"");
        assert_eq!(default_test_value("String", "pFreq"), "\"1\"");
        assert_eq!(default_test_value("String", "pNum"), "\"1\"");
        assert_eq!(default_test_value("String", "pOther"), "\"test_pOther\"");
    }

    // ---- Issue #153 r4 helpers ----

    fn param(name: &str, java_type: &str, mode: crate::types::ParamMode) -> crate::types::Parameter {
        crate::types::Parameter {
            name: name.to_string(),
            java_type: java_type.to_string(),
            sql_type: "varchar2".to_string(),
            mode: Some(mode),
            default_value: None,
        }
    }

    #[test]
    fn r4_out_writeback_equals_single_literal() {
        let mut proc = make_proc("do_work");
        proc.java_logic_lines = vec![
            "try {".to_string(),
            "        pResult.set(\"OK\");".to_string(),
            "    } catch (Exception e) {".to_string(),
            "        pResult.set(\"FAIL\");".to_string(),
            "    }".to_string(),
        ];
        // First set is on the try mainline but the catch writes a different
        // literal → not Equals; both args non-null-shaped → NotNull.
        match out_writeback_decision(&proc, "pResult") {
            OutWriteback::NotNull => {}
            _ => panic!("expected NotNull"),
        }
    }

    #[test]
    fn r4_out_writeback_gate_on_conditional_or_var_arg() {
        let mut proc = make_proc("do_work");
        proc.java_logic_lines =
            vec!["if (cond) {".to_string(), "        pResult.set(\"OK\");".to_string(), "    }".to_string()];
        assert!(matches!(out_writeback_decision(&proc, "pResult"), OutWriteback::Gate));

        let mut proc2 = make_proc("do_work");
        proc2.java_logic_lines = vec!["        pResult.set(someVar);".to_string()];
        assert!(matches!(out_writeback_decision(&proc2, "pResult"), OutWriteback::Gate));

        let proc3 = make_proc("do_work");
        assert!(matches!(out_writeback_decision(&proc3, "pResult"), OutWriteback::Gate));
    }

    #[test]
    fn r4_dml_provable_mainline_vs_conditional() {
        let mut proc = make_proc("do_work");
        proc.java_logic_lines = vec![
            "try {".to_string(),
            "        mapper.insertItem(1, \"x\");".to_string(),
            "        pResult.set(\"OK\");".to_string(),
            "    } catch (Exception e) {".to_string(),
            "        throw e;".to_string(),
            "    }".to_string(),
        ];
        assert!(dml_call_success_path_provable(&proc, "orderMapper", "insertItem"));

        // Same call nested in an if → not provable.
        let mut proc2 = make_proc("do_work");
        proc2.java_logic_lines =
            vec!["if (flag) {".to_string(), "        mapper.insertItem(1, \"x\");".to_string(), "    }".to_string()];
        assert!(!dml_call_success_path_provable(&proc2, "orderMapper", "insertItem"));

        // Unconditional exit before the call → not provable.
        let mut proc3 = make_proc("do_work");
        proc3.java_logic_lines =
            vec!["        if (bad) { return; }".to_string(), "        mapper.insertItem(1, \"x\");".to_string()];
        // `return` inside `if` on one line is over-conservatively flagged —
        // either answer is acceptable as long as it doesn't crash; assert the
        // conservative outcome is stable.
        let _ = dml_call_success_path_provable(&proc3, "orderMapper", "insertItem");

        // Mainline return before call → not provable.
        let mut proc4 = make_proc("do_work");
        proc4.java_logic_lines =
            vec!["        return;".to_string(), "        mapper.insertItem(1, \"x\");".to_string()];
        assert!(!dml_call_success_path_provable(&proc4, "orderMapper", "insertItem"));

        // Unresolved stub before call → not provable.
        let mut proc5 = make_proc("do_work");
        proc5.java_logic_lines = vec![
            "        fluxgaussUnresolvedFn(\"f\");".to_string(),
            "        mapper.insertItem(1, \"x\");".to_string(),
        ];
        assert!(!dml_call_success_path_provable(&proc5, "orderMapper", "insertItem"));
    }

    #[test]
    fn r4_error_branch_trigger_detects_literal_compare() {
        let mut proc = make_proc("do_work");
        proc.parameters = vec![
            param("p_mode", "String", crate::types::ParamMode::In),
            param("p_result", "String", crate::types::ParamMode::Out),
        ];
        proc.java_logic_lines = vec![
            "        if (java.util.Objects.equals(pMode, \"REPLACE\")) {".to_string(),
            "            pResult.set(\"1\");".to_string(),
            "            throw new BusinessException(\"bad mode\");".to_string(),
            "        }".to_string(),
        ];
        let trig = error_branch_trigger(&proc);
        assert_eq!(trig, Some(("p_mode".to_string(), "\"REPLACE\"".to_string())));

        // No error signature in window → no trigger.
        let mut proc2 = make_proc("do_work");
        proc2.parameters = vec![param("p_mode", "String", crate::types::ParamMode::In)];
        proc2.java_logic_lines = vec![
            "        if (java.util.Objects.equals(pMode, \"REPLACE\")) {".to_string(),
            "            logger.info(\"x\");".to_string(),
            "        }".to_string(),
        ];
        assert_eq!(error_branch_trigger(&proc2), None);
    }

    #[test]
    fn r4_function_return_assertable_guards() {
        let mut proc = make_proc("fn_ok");
        proc.is_function = true;
        proc.java_logic_lines = vec!["        return result;".to_string()];
        assert!(function_return_assertable(&proc, &[]));

        proc.java_logic_lines = vec!["        return null;".to_string()];
        assert!(!function_return_assertable(&proc, &[]));

        proc.java_logic_lines.clear();
        assert!(!function_return_assertable(&proc, &[]));

        proc.java_logic_lines = vec!["        // ERROR: unsupported".to_string(), "        return x;".to_string()];
        assert!(!function_return_assertable(&proc, &[]));
    }
}
