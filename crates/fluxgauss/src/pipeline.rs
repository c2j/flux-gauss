use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use crate::config::AppConfig;
use crate::context::AnalysisContext;
use crate::incremental::IncrementalState;
use crate::types::{
    AnalyzedPackages, ConversionError, PackageInfo, PackageSummary, ParsedPackages, SkippedItem, UnresolvedCall,
};

pub struct FileValidateResult {
    pub basename: String,
    pub errors: Vec<ogsql_parser::ParserError>,
    pub warnings: Vec<ogsql_parser::ParserError>,
    pub package_consistency_errors: Vec<ogsql_parser::PackageConsistencyError>,
    pub undefined_variables: Vec<ogsql_parser::UndefinedVariableError>,
}

pub struct ValidateResult {
    pub file_results: Vec<FileValidateResult>,
    pub error_file_count: usize,
    pub warning_file_count: usize,
}

impl ValidateResult {
    pub fn has_errors(&self) -> bool {
        self.error_file_count > 0
    }
}

pub struct PipelineResult {
    pub packages: Vec<crate::types::PackageInfo>,
    pub generated_files: Vec<String>,
    pub errors: Vec<ConversionError>,
    pub warnings: Vec<String>,
    pub skipped: Vec<crate::types::SkippedItem>,
    pub unresolved_calls: Vec<UnresolvedCall>,
    pub stub_count: usize,
    pub stub_reasons: HashMap<(String, usize), Vec<String>>,
    pub test_file_count: usize,
    pub itest_file_count: usize,
    /// Issue #148: integration tests that got no effective assertion
    pub it_assertion_gaps: Vec<crate::generate::itest::ItestAssertionGap>,
    /// Issue #153 r3-C: `${}` table-name/fragment placeholders audited by
    /// the bound-vs-stub policy (bound kept / unbound stubbed).
    pub dyn_table_items: Vec<crate::generate::mapper::DynTablePlaceholder>,
    /// Issue #153 r7-1: mapper-SQL → DB function dependencies
    /// (deployable → itest-functions.sql/db/functions.sql; else FUNCTION_DEPLOYMENT_GAP).
    pub sql_fn_deps: Vec<crate::sql_fn_dep::SqlFnDependency>,
    /// Issue #151: selected routines calling unresolvable callees even
    /// after the dependency_graph file-level fallback. Non-empty → the
    /// conversion must fail rather than emit non-compiling Java.
    pub filter_missing_callees: Vec<crate::proc_filter::MissingCallee>,
    pub total_dml: usize,
    pub total_cross_calls: usize,
    /// Packages dropped entirely by procedure_filter (#120)
    pub filter_dropped_packages: Vec<PackageInfo>,
    /// procedure_filter entries that matched no routine (#121)
    pub filter_unmatched: Vec<String>,
}

pub fn phase0_validate(sql_files: &[PathBuf]) -> ValidateResult {
    let total = sql_files.len();
    let mut file_results = Vec::new();
    let mut all_defined_funcs: Vec<String> = Vec::new();

    for (idx, sql_file) in sql_files.iter().enumerate() {
        let basename = sql_file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        crate::progress::progress_bar("Validate", idx + 1, total, &format!("Validating {}", basename));

        let content = match std::fs::read(sql_file) {
            Ok(bytes) => match ogsql_parser::token::decode_sql_file(&bytes) {
                Ok((s, _enc)) => s.replace("\r\n", "\n").replace('\r', "\n"),
                Err(e) => {
                    file_results.push(FileValidateResult {
                        basename,
                        errors: vec![ogsql_parser::ParserError::Warning {
                            message: format!("encoding detection failed: {}", e),
                            location: ogsql_parser::SourceLocation::default(),
                            level: ogsql_parser::linter::WarningLevel::Caution,
                        }],
                        warnings: Vec::new(),
                        package_consistency_errors: Vec::new(),
                        undefined_variables: Vec::new(),
                    });
                    continue;
                }
            },
            Err(e) => {
                file_results.push(FileValidateResult {
                    basename,
                    errors: vec![ogsql_parser::ParserError::Warning {
                        message: format!("cannot read file: {}", e),
                        location: ogsql_parser::SourceLocation::default(),
                        level: ogsql_parser::linter::WarningLevel::Caution,
                    }],
                    warnings: Vec::new(),
                    package_consistency_errors: Vec::new(),
                    undefined_variables: Vec::new(),
                });
                continue;
            }
        };

        let tokens = match ogsql_parser::Tokenizer::new(&content).tokenize() {
            Ok(t) => t,
            Err(e) => {
                file_results.push(FileValidateResult {
                    basename,
                    errors: vec![ogsql_parser::ParserError::TokenizerError(e)],
                    warnings: Vec::new(),
                    package_consistency_errors: Vec::new(),
                    undefined_variables: Vec::new(),
                });
                continue;
            }
        };

        let mut parser = ogsql_parser::Parser::with_source(tokens, content.clone());
        let stmts = parser.parse_with_text();
        let parse_errors = parser.errors().to_vec();

        let pkg_errors = ogsql_parser::validate_package_consistency(&stmts);
        let own_funcs = collect_defined_routine_names(&stmts);
        all_defined_funcs.extend(own_funcs);

        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        for err in &parse_errors {
            if is_warning(err) {
                warnings.push(err.clone());
            } else {
                errors.push(err.clone());
            }
        }

        let var_errors = validate_pl_variables_from_stmts(&stmts, &all_defined_funcs);
        for ve in &var_errors {
            warnings.push(ogsql_parser::ParserError::Warning {
                message: format_undefined_var_error(ve),
                location: ogsql_parser::SourceLocation::default(),
                level: ogsql_parser::linter::WarningLevel::Caution,
            });
        }

        file_results.push(FileValidateResult {
            basename,
            errors,
            warnings,
            package_consistency_errors: pkg_errors,
            undefined_variables: var_errors,
        });
    }

    crate::progress::progress_done("Validate", total);

    let error_file_count = file_results.iter().filter(|r| r.errors.iter().any(|e| !is_warning(e))).count();
    let warning_file_count =
        file_results.iter().filter(|r| r.errors.iter().all(is_warning) && !r.warnings.is_empty()).count();

    ValidateResult { file_results, error_file_count, warning_file_count }
}

fn collect_defined_routine_names(stmts: &[ogsql_parser::StatementInfo]) -> Vec<String> {
    use ogsql_parser::ast::Statement;
    let mut names = Vec::new();
    for si in stmts {
        match &si.statement {
            Statement::CreateProcedure(p) => {
                names.push(p.name.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>().join("."));
            }
            Statement::CreateFunction(f) => {
                names.push(f.name.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>().join("."));
            }
            Statement::CreatePackageBody(b) => {
                for item in &b.items {
                    match item {
                        ogsql_parser::ast::PackageItem::Procedure(p) => {
                            names.push(p.name.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>().join("."));
                        }
                        ogsql_parser::ast::PackageItem::Function(f) => {
                            names.push(f.name.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>().join("."));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    names.sort();
    names.dedup();
    names
}

fn validate_pl_variables_from_stmts(
    stmts: &[ogsql_parser::StatementInfo],
    known_funcs: &[String],
) -> Vec<ogsql_parser::UndefinedVariableError> {
    use ogsql_parser::ast::Statement;
    let mut warnings = Vec::new();
    let funcs_str: Vec<&str> = known_funcs.iter().map(|s| s.as_str()).collect();
    for si in stmts {
        match &si.statement {
            Statement::CreateProcedure(proc) => {
                if let Some(ref block) = proc.block {
                    let vars = ogsql_parser::validate_pl_variables_with_extra_vars_and_funcs(
                        block,
                        &proc.parameters,
                        &[],
                        &funcs_str,
                        false,
                    );
                    warnings.extend(vars);
                }
            }
            Statement::CreateFunction(func) => {
                if let Some(ref block) = func.block {
                    let vars = ogsql_parser::validate_pl_variables_with_extra_vars_and_funcs(
                        block,
                        &func.parameters,
                        &[],
                        &funcs_str,
                        false,
                    );
                    warnings.extend(vars);
                }
            }
            Statement::Do(do_stmt) => {
                if let Some(ref block) = do_stmt.block {
                    let vars = ogsql_parser::validate_pl_variables_with_extra_vars_and_funcs(
                        block,
                        &[],
                        &[],
                        &funcs_str,
                        false,
                    );
                    warnings.extend(vars);
                }
            }
            Statement::CreatePackageBody(body) => {
                let pkg_vars: Vec<&str> = body
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        ogsql_parser::ast::PackageItem::Variable(v) => Some(v.name.as_str()),
                        _ => None,
                    })
                    .collect();
                for item in &body.items {
                    match item {
                        ogsql_parser::ast::PackageItem::Procedure(proc) => {
                            if let Some(ref block) = proc.block {
                                let vars = ogsql_parser::validate_pl_variables_with_extra_vars_and_funcs(
                                    block,
                                    &proc.parameters,
                                    &pkg_vars,
                                    &funcs_str,
                                    false,
                                );
                                warnings.extend(vars);
                            }
                        }
                        ogsql_parser::ast::PackageItem::Function(func) => {
                            if let Some(ref block) = func.block {
                                let vars = ogsql_parser::validate_pl_variables_with_extra_vars_and_funcs(
                                    block,
                                    &func.parameters,
                                    &pkg_vars,
                                    &funcs_str,
                                    false,
                                );
                                warnings.extend(vars);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    warnings
}

fn is_warning(e: &ogsql_parser::ParserError) -> bool {
    matches!(
        e,
        ogsql_parser::ParserError::Warning { .. } | ogsql_parser::ParserError::ReservedKeywordAsIdentifier { .. }
    )
}

fn format_undefined_var_error(ve: &ogsql_parser::UndefinedVariableError) -> String {
    let line_info = ve.location.as_ref().map(|sp| format!(":{}", sp.start.line)).unwrap_or_default();
    format!("undefined variable '{}' in {}{}", ve.variable_name, ve.context, line_info)
}

pub fn run_pipeline(
    sql_files: &[PathBuf],
    config: &AppConfig,
    incremental: &mut IncrementalState,
    debug: bool,
) -> PipelineResult {
    let _base_package = config.base_package_or_default();
    let mut ctx = AnalysisContext::new();
    if let Some(shims) = &config.composite_type_shims {
        for shim in shims {
            let name = shim.sql_type.trim().to_lowercase();
            if name.is_empty() {
                continue;
            }
            let mut fields = std::collections::HashMap::new();
            if let Some(declared) = &shim.fields {
                for (fname, ftype) in declared {
                    let ft = ftype.trim();
                    if ft.is_empty() {
                        continue;
                    }
                    // Values are SQL types (`text[]`); java-looking types
                    // (`java.util.List<String>`) pass through unchanged.
                    let jt = shim_field_java_type(ft);
                    fields.insert(fname.trim().to_lowercase(), jt);
                }
            }
            ctx.composite_type_shims.insert(name, fields);
        }
    }

    // Snapshot pre-run package set for stale-output cleanup (#120)
    let old_pkg_names = incremental.manifest_packages();
    let mut filter_unmatched: Vec<String> = Vec::new();
    let mut filter_missing_callees: Vec<crate::proc_filter::MissingCallee> = Vec::new();

    let mut parsed = phase1_parse(sql_files, config, incremental);

    // ── Phase 1.5: procedure_filter + dependency closure (#120) ──
    if let Some(filter_cfg) = &config.procedure_filter {
        if !filter_cfg.is_empty() {
            let entries = crate::proc_filter::parse_filter_entries(filter_cfg);
            if !entries.is_empty() {
                // Issue #151: pass the dependency_graph closure files so an
                // incomplete AST closure can fall back to file-level closure.
                let dg_files: Vec<PathBuf> =
                    if crate::depgraph::is_enabled(config) { sql_files.to_vec() } else { Vec::new() };
                let dg_ref = if dg_files.is_empty() { None } else { Some(dg_files.as_slice()) };
                let stats = crate::proc_filter::apply_procedure_filter_with_fallback(&mut parsed, &entries, dg_ref);
                filter_unmatched = stats.unmatched.clone();
                filter_missing_callees = stats.missing_callees.clone();
                if !stats.unmatched.is_empty() {
                    tracing::warn!("procedure_filter unmatched entries: {:?}", stats.unmatched);
                }
                println!(
                    "  procedure_filter: {} target + {} closure, {} excluded",
                    stats.targets, stats.closure, stats.excluded
                );
            }
        }
    }

    // DDL-only sources join routine files for schema scans (never parsed) (#120)
    let ddl_files = config.resolve_ddl_files();
    let schema_files: Vec<PathBuf> = if ddl_files.is_empty() {
        sql_files.to_vec()
    } else {
        let mut v = sql_files.to_vec();
        for f in ddl_files {
            if !v.contains(&f) {
                v.push(f);
            }
        }
        v
    };

    let mut analyzed = phase2_analyze(parsed, &mut ctx, &schema_files, debug);

    // ── Issue #151: post-analyze closure validation ──
    // Analyze-time service-call resolution (incl. dynamic-SQL reconstruction)
    // can emit `{Pkg}Service.method(...)` calls to routines the AST-edge
    // closure excluded — uncompilable Java. Fall back to the file-level
    // closure (all resolved source files) and re-run parse+analyze; the
    // remaining genuinely-missing callees are reported (#151).
    let missing_calls = detect_missing_service_calls(&analyzed);
    if !missing_calls.is_empty() {
        println!(
            "  procedure_filter: analyze 发现 {} 处跨包调用目标不在闭包内（#151）— 回退 dependency_graph 文件级闭包重转",
            missing_calls.len()
        );
        for m in missing_calls.iter().take(10) {
            println!("    - {} :: {} → {}.{}", m.0, m.1, m.2, m.3);
        }
        let mut re_parsed = phase1_parse(sql_files, config, incremental);
        let mut re_ctx = crate::context::AnalysisContext::new();
        re_ctx.composite_type_shims = ctx.composite_type_shims.clone();
        if let Some(filter_cfg) = &config.procedure_filter {
            let entries = crate::proc_filter::parse_filter_entries(filter_cfg);
            if !entries.is_empty() {
                let file_seeds: Vec<PathBuf> = sql_files.to_vec();
                crate::proc_filter::apply_procedure_filter_with_fallback(&mut re_parsed, &entries, Some(&file_seeds));
            }
        }
        let re_analyzed = phase2_analyze(re_parsed, &mut re_ctx, &schema_files, debug);
        let still_missing = detect_missing_service_calls(&re_analyzed);
        if !still_missing.is_empty() {
            println!(
                "  ⚠ procedure_filter: 文件级回退后仍有 {} 处缺失 callee（定义包不在 sources，生成 TOBEFIX stub）",
                still_missing.len()
            );
        }
        ctx = re_ctx;
        analyzed = re_analyzed;
    }
    let (generated, test_count, itest_count, errors, itest_assertion_gaps, dyn_table_items, sql_fn_deps) =
        phase3_generate(&mut analyzed, config, incremental, &schema_files, debug);

    // Remove generated files for packages that left the source set — including
    // packages dropped entirely by procedure_filter (#120). Mirrors the
    // Python engine's _clean_stale_packages.
    clean_stale_package_files(
        std::path::Path::new(&config.output_dir_or_default()),
        &analyzed.packages,
        &old_pkg_names,
        &config.base_package_or_default(),
    );

    let packages = analyzed.packages;
    let skipped = analyzed.skipped;
    let filter_dropped_packages = analyzed.filter_dropped;

    let total_dml: usize = packages.iter().flat_map(|p| p.procedures.iter()).map(|p| p.dml_statements.len()).sum();
    let total_cross_calls: usize =
        packages.iter().flat_map(|p| p.procedures.iter()).map(|p| p.service_calls.len()).sum();

    PipelineResult {
        packages,
        generated_files: generated,
        errors,
        warnings: analyzed.warnings,
        skipped,
        unresolved_calls: ctx.unresolved_calls.clone(),
        stub_count: ctx.stub_procedures.len(),
        stub_reasons: ctx.stub_reasons.clone(),
        test_file_count: test_count,
        itest_file_count: itest_count,
        it_assertion_gaps: itest_assertion_gaps,
        dyn_table_items,
        sql_fn_deps,
        filter_missing_callees,
        total_dml,
        total_cross_calls,
        filter_dropped_packages,
        filter_unmatched,
    }
}

/// Resolve a declared shim field SQL type to its Java type. `T[]` maps to
/// `java.util.List<E>` with the ELEMENT type resolved (review P2-H:
/// `sql_type_to_java` collapses every `T[]` to `List<String>`, which breaks
/// `integer[]` shims — `.add(<Long>)` would not compile against `List<String>`).
fn shim_field_java_type(ft: &str) -> String {
    let ft = ft.trim();
    if ft.contains('<') || ft.contains('.') {
        return ft.to_string();
    }
    if let Some(elem) = ft.strip_suffix("[]") {
        let elem_java = crate::type_map::sql_type_to_java(elem)
            .or_else(|| crate::type_map::sql_type_to_java(&crate::extract::normalize_sql_type(elem)))
            .unwrap_or("Object");
        return format!("java.util.List<{}>", elem_java);
    }
    crate::type_map::sql_type_to_java(ft)
        .or_else(|| crate::type_map::sql_type_to_java(&crate::extract::normalize_sql_type(ft)))
        .map(|s| s.to_string())
        .unwrap_or_else(|| "Object".into())
}

/// Delete the four generated artifacts of packages present in the previous
/// manifest but absent from the current package set (#120). The Rust engine
/// lays out all packages under `base_package` (per-package `java_packages`
/// mapping is not yet supported), so paths derive from it directly.
fn clean_stale_package_files(
    output_dir: &std::path::Path,
    packages: &[PackageInfo],
    old_pkg_names: &std::collections::HashSet<String>,
    base_package: &str,
) {
    // Compare by emitted class name, not raw package_name: schema-qualified
    // routines may register the same package under different casings
    // (BIGFUND vs bigfund), which merge_package_info folds into one
    // PackageInfo whose surviving package_name is order-dependent. Comparing
    // raw names would treat the live package as stale and delete its files.
    let current: std::collections::HashSet<String> =
        packages.iter().map(|p| crate::naming::package_to_classname(&p.package_name)).collect();
    let jp_path = base_package.replace('.', "/");
    for pkg_name in old_pkg_names {
        if current.contains(&crate::naming::package_to_classname(pkg_name)) {
            continue;
        }
        let class_name = crate::naming::package_to_classname(pkg_name);
        let stale = [
            output_dir.join(format!("src/main/java/{}/service/{}Service.java", jp_path, class_name)),
            output_dir.join(format!("src/main/java/{}/mapper/{}Mapper.java", jp_path, class_name)),
            output_dir.join(format!("src/main/resources/mapper/{}Mapper.xml", class_name)),
            output_dir.join(format!("src/test/java/{}/service/{}ServiceTest.java", jp_path, class_name)),
        ];
        for f in stale {
            if f.exists() {
                let _ = std::fs::remove_file(&f);
                println!("    Removed: {}", f.strip_prefix(output_dir).unwrap_or(&f).display());
            }
        }
    }
}

fn phase1_parse(sql_files: &[PathBuf], config: &AppConfig, incremental: &mut IncrementalState) -> ParsedPackages {
    let base_package = config.base_package_or_default();

    let mut packages = Vec::new();
    let mut skipped = Vec::new();
    let mut errors = Vec::new();
    let mut orphan_custom_types: HashMap<String, crate::types::CustomTypeInfo> = HashMap::new();
    let mut package_origins: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut total_statements_parsed = 0usize;
    let total = sql_files.len();

    for (idx, sql_file) in sql_files.iter().enumerate() {
        let basename = sql_file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();

        if incremental.is_cached(sql_file) {
            if let Some(ast_json) = incremental.load_cached_ast(sql_file) {
                if let Ok(parse_output) = serde_json::from_str::<ogsql_parser::parser::ParseOutput>(&ast_json) {
                    total_statements_parsed += parse_output.statements.len();
                    track_package_origins(&parse_output, &mut package_origins);
                    let result = crate::extract::extract_from_parse_output(
                        &parse_output,
                        &sql_file.to_string_lossy(),
                        &base_package,
                    );
                    let mut result = result;
                    merge_file_packages(&mut result, sql_file, &mut skipped);
                    let package_names: Vec<String> =
                        result.packages.iter().map(|pkg| pkg.package_name.clone()).collect();
                    let java_package = result.packages.first().map(|pkg| pkg.java_package.as_str()).unwrap_or("");
                    let _ = incremental.update_file_packages(sql_file, &package_names, java_package);
                    packages.extend(result.packages);
                    skipped.extend(result.skipped);
                    errors.extend(result.errors);
                    for (name, ct) in result.orphan_custom_types {
                        orphan_custom_types.entry(name).or_insert(ct);
                    }
                    crate::progress::progress_bar("Parse", idx + 1, total, &format!("Cached {}", basename));
                    continue;
                }
            }
        }

        crate::progress::progress_bar("Parse", idx + 1, total, &format!("Parsing {}", basename));

        let content = match std::fs::read(sql_file) {
            Ok(bytes) => match ogsql_parser::token::decode_sql_file(&bytes) {
                Ok((s, _enc)) => s.replace("\r\n", "\n").replace('\r', "\n"),
                Err(e) => {
                    errors.push(ConversionError::Io {
                        path: sql_file.to_string_lossy().into_owned(),
                        message: format!("encoding detection failed: {}", e),
                    });
                    continue;
                }
            },
            Err(e) => {
                errors.push(ConversionError::Io {
                    path: sql_file.to_string_lossy().into_owned(),
                    message: e.to_string(),
                });
                continue;
            }
        };

        let tokens = match ogsql_parser::Tokenizer::new(&content).tokenize() {
            Ok(t) => t,
            Err(e) => {
                errors.push(ConversionError::Parse {
                    path: sql_file.to_string_lossy().into_owned(),
                    message: format!("{:?}", e),
                });
                continue;
            }
        };

        let stmts_with_info = ogsql_parser::Parser::with_source(tokens, content).parse_with_text();
        total_statements_parsed += stmts_with_info.len();
        let parse_output =
            ogsql_parser::parser::ParseOutput { statements: stmts_with_info, errors: Vec::new(), comments: Vec::new() };
        track_package_origins(&parse_output, &mut package_origins);

        if let Ok(json) = serde_json::to_string(&parse_output) {
            let _ = incremental.save_cached_ast(sql_file, &json);
        }

        let mut result =
            crate::extract::extract_from_parse_output(&parse_output, &sql_file.to_string_lossy(), &base_package);
        merge_file_packages(&mut result, sql_file, &mut skipped);
        let package_names: Vec<String> = result.packages.iter().map(|pkg| pkg.package_name.clone()).collect();
        let java_package = result.packages.first().map(|pkg| pkg.java_package.as_str()).unwrap_or("");
        let _ = incremental.update_file_packages(sql_file, &package_names, java_package);

        packages.extend(result.packages);
        skipped.extend(result.skipped);
        errors.extend(result.errors);
        for (name, ct) in result.orphan_custom_types {
            orphan_custom_types.entry(name).or_insert(ct);
        }
    }

    crate::progress::progress_done("Parse", total);

    // Key on the emitted Service class, not the raw package name: that is the
    // real invariant (one PackageInfo per generated file). Raw names differing
    // only in case — app.PKG_LOG vs other.pkg_log — collapse to the same
    // LogService.java, so keying on them would still let one silently
    // overwrite the other.
    let mut packages_by_name: BTreeMap<String, PackageInfo> = BTreeMap::new();
    for package in packages {
        let key = crate::naming::package_to_classname(&package.package_name);
        if let Some(existing) = packages_by_name.get_mut(&key) {
            merge_package_info(existing, package, &mut skipped);
        } else {
            packages_by_name.insert(key, package);
        }
    }
    let packages: Vec<PackageInfo> = packages_by_name.into_values().collect();
    let summaries = packages.iter().map(PackageSummary::from_package).collect();
    let _ = incremental.save_manifest();

    let mut warnings: Vec<String> = package_origins
        .into_iter()
        .filter_map(|(registration_name, qualified_names)| {
            (qualified_names.len() > 1).then(|| {
                format!(
                    "Package registration collision: {} fold into '{}'; schemas are merged for Python parity",
                    qualified_names.into_iter().collect::<Vec<_>>().join(", "),
                    registration_name,
                )
            })
        })
        .collect();

    // Issue #136: input that parses into statements but yields zero packages
    // must not exit silently with a skeleton-only output (e.g. schema-qualified
    // `END schema.pkg;` defeated the package-body parser). Surface a WARNING.
    if packages.is_empty() && total_statements_parsed > 0 {
        warnings.push(format!(
            "WARNING: parsed {} statement(s) from {} SQL file(s) but extracted 0 packages / 0 procedures — output is a skeleton only. Common cause: parser-unsupported syntax (e.g. schema-qualified END <schema>.<pkg>;); see issue #136.",
            total_statements_parsed,
            sql_files.len(),
        ));
    }

    ParsedPackages { packages, summaries, warnings, skipped, errors, filter_dropped: Vec::new(), orphan_custom_types }
}

/// Issue #144 P0 (Python parity): one source file yields ONE PackageInfo —
/// all PACKAGE/PROCEDURE declarations in the file merge into a single
/// Service/Mapper/Test. `package_name` follows Python's rule: the first
/// extracted procedure's `package`, falling back to the file stem. Each
/// ProcedureInfo keeps its own `package` so qualified call resolution still
/// sees the original package qualifier.
fn merge_file_packages(result: &mut crate::extract::ExtractionResult, sql_file: &Path, skipped: &mut Vec<SkippedItem>) {
    if result.packages.len() <= 1 {
        return;
    }
    // Python `procedures[0]` = 文件内按语句序的第一个过程；用
    // source_start_line 取同一序位（包 flush 顺序不一定等于语句序）。
    let first_proc_package = result
        .packages
        .iter()
        .flat_map(|pkg| pkg.procedures.iter())
        .min_by_key(|p| p.source_start_line)
        .map(|p| p.package.clone())
        .unwrap_or_default();
    let merged_name = if first_proc_package.is_empty() {
        sql_file.file_stem().and_then(|s| s.to_str()).unwrap_or("unknown").to_string()
    } else {
        first_proc_package
    };
    let mut merged = result.packages.remove(0);
    merged.package_name = merged_name.clone();
    for pkg in result.packages.drain(..) {
        merge_package_info(&mut merged, pkg, skipped);
    }
    // 合并后 proc.package 统一为所属 PackageInfo 名：限定调用
    // `pkg_x.f()` 命中合并包名时 `is_self_call` 判定为 `this.`（同文件
    // 兄弟包调用在单 Service 语义下本就是自调用）；原始限定名仍保留在
    // proc.name / proc.source_file 中供注释与过滤使用。
    for proc in &mut merged.procedures {
        proc.package = merged_name.clone();
    }
    result.packages = vec![merged];
}

fn merge_package_info(existing: &mut PackageInfo, incoming: PackageInfo, skipped: &mut Vec<SkippedItem>) {
    if existing.source_files.is_empty() && !existing.source_file.is_empty() {
        existing.source_files.push(existing.source_file.clone());
    }
    for source_file in incoming.source_files.iter().chain(std::iter::once(&incoming.source_file)) {
        if !source_file.is_empty() && !existing.source_files.contains(source_file) {
            existing.source_files.push(source_file.clone());
        }
    }

    // Issue #144 R1-R2 (PR #145 review, gh_comment 4731279917) / R2-R2
    // (gh_comment 4733650505): dedup key is the full overload signature —
    // shared with extract.rs dedup_procedures via ProcedureInfo::
    // overload_signature so both stages agree on what an overload is.
    let mut seen: BTreeSet<String> = existing.procedures.iter().map(|p| p.overload_signature()).collect();
    for proc in incoming.procedures {
        let key = proc.overload_signature();
        if !seen.insert(key) {
            skipped.push(SkippedItem {
                item_type: "ROUTINE".into(),
                name: proc.name.clone(),
                source_file: proc.source_file.clone(),
                line_number: proc.source_start_line,
                reason: format!(
                    "Duplicate routine while merging package {}; kept first definition",
                    existing.package_name
                ),
            });
        } else {
            existing.procedures.push(proc);
        }
    }

    for (name, value) in incoming.package_vars {
        match existing.package_vars.entry(name) {
            std::collections::hash_map::Entry::Occupied(occupied) => {
                let dup_name = occupied.key().clone();
                skipped.push(SkippedItem {
                    item_type: "PACKAGE_VARS".into(),
                    name: dup_name,
                    source_file: incoming.source_file.clone(),
                    line_number: 0,
                    reason: format!(
                        "Conflicting package variable while merging {}; kept first definition",
                        existing.package_name
                    ),
                });
            }
            std::collections::hash_map::Entry::Vacant(vacant) => {
                vacant.insert(value);
            }
        }
    }
    for (name, value) in incoming.custom_types {
        match existing.custom_types.entry(name) {
            std::collections::hash_map::Entry::Occupied(occupied) => {
                let dup_name = occupied.key().clone();
                skipped.push(SkippedItem {
                    item_type: "CUSTOM_TYPES".into(),
                    name: dup_name,
                    source_file: incoming.source_file.clone(),
                    line_number: 0,
                    reason: format!(
                        "Conflicting custom type while merging {}; kept first definition",
                        existing.package_name
                    ),
                });
            }
            std::collections::hash_map::Entry::Vacant(vacant) => {
                vacant.insert(value);
            }
        }
    }
    existing.comments.extend(incoming.comments);
    existing.table_refs.extend(incoming.table_refs);
    if !incoming.java_package.is_empty() {
        if existing.java_package.is_empty() {
            existing.java_package = incoming.java_package;
        } else if existing.java_package != incoming.java_package {
            skipped.push(SkippedItem {
                item_type: "JAVA_PACKAGE".into(),
                name: existing.package_name.clone(),
                source_file: incoming.source_file,
                line_number: 0,
                reason: format!(
                    "Conflicting Java package while merging {}; kept first definition",
                    existing.package_name
                ),
            });
        }
    }
}

fn track_package_origins(
    parse_output: &ogsql_parser::parser::ParseOutput,
    origins: &mut BTreeMap<String, BTreeSet<String>>,
) {
    use ogsql_parser::ast::Statement;

    for statement in &parse_output.statements {
        let name = match &statement.statement {
            Statement::CreatePackage(pkg) => Some(&pkg.node.name),
            Statement::CreatePackageBody(pkg) => Some(&pkg.node.name),
            _ => None,
        };
        let Some(name) = name else { continue };
        let Some(registration_name) = name.last() else { continue };
        origins.entry(crate::naming::package_to_classname(registration_name)).or_default().insert(name.join("."));
    }
}

fn phase2_analyze(
    parsed: ParsedPackages,
    ctx: &mut AnalysisContext,
    sql_files: &[PathBuf],
    debug: bool,
) -> AnalyzedPackages {
    let mut errors = Vec::new();
    let mut packages = parsed.packages;
    ctx.debug = debug;

    // P1-1 (review #129): summaries and sibling overload tables are snapshots
    // taken at extraction time, before custom-type resolution runs inside
    // analyze_procedure. Params typed as a custom record/collection still carry
    // `Object` here, so callers would coerce OUT args / emit AtomicReference
    // against the stale type. Re-resolve them against each package's
    // custom_types up front.
    let pkg_types_by_name: HashMap<String, HashMap<String, crate::types::CustomTypeInfo>> =
        packages.iter().map(|p| (p.package_name.to_lowercase(), p.custom_types.clone())).collect();
    let resolve_params = |params: &mut [crate::types::Parameter], pkg_name: &str| {
        let ct_map = pkg_types_by_name.get(&pkg_name.to_lowercase());
        if let Some(ct_map) = ct_map {
            for p in params.iter_mut() {
                if p.java_type == "Object" {
                    if let Some(ct) = crate::extract::find_custom_type(ct_map, &p.sql_type) {
                        p.java_type = crate::extract::custom_type_java_type(ct);
                    }
                }
            }
        }
    };
    let mut proc_summaries: std::collections::HashMap<String, PackageSummary> =
        parsed.summaries.iter().map(|s| (s.name.clone(), s.clone())).collect();
    for summary in proc_summaries.values_mut() {
        for proc_in_summary in &mut summary.procedures {
            let pkg_name = if !proc_in_summary.package.is_empty() {
                proc_in_summary.package.clone()
            } else {
                summary.name.clone()
            };
            resolve_params(&mut proc_in_summary.parameters, &pkg_name);
        }
    }

    let ddl_schema = crate::generate::itest::parse_table_ddl(sql_files);

    let all_pkg_names: Vec<String> = proc_summaries.keys().cloned().collect();

    // Build a global map: java_method_name → all candidate GlobalFnEntry across all procedures.
    // `full_proc_lookup` resolves each summary back to its ProcedureInfo so the
    // entry can carry the callee's actual IN-param signature types (IS NULL
    // sentinel params stay boxed — review P3-I on PR #133).
    let full_proc_lookup: HashMap<(String, String), &crate::types::ProcedureInfo> = packages
        .iter()
        .flat_map(|pk| {
            pk.procedures.iter().map(move |pr| {
                let pkg_key =
                    if pr.package.is_empty() { pk.package_name.to_lowercase() } else { pr.package.to_lowercase() };
                ((pkg_key, pr.proc_name.to_lowercase()), pr)
            })
        })
        .collect();
    let mut global_proc_map: HashMap<String, Vec<crate::types::GlobalFnEntry>> = HashMap::new();
    for summary in proc_summaries.values() {
        for proc_in_summary in &summary.procedures {
            let method_name = crate::naming::java_method_name(&proc_in_summary.proc_name);
            let svc_pkg = if !proc_in_summary.package.is_empty() {
                proc_in_summary.package.clone()
            } else {
                summary.name.clone()
            };
            let class_name = crate::naming::package_to_classname(&svc_pkg);
            let mut c = class_name.chars();
            let svc_var = match c.next() {
                Some(f) => f.to_ascii_lowercase().to_string() + c.as_str(),
                None => String::new(),
            };
            let full_proc =
                full_proc_lookup.get(&(svc_pkg.to_lowercase(), proc_in_summary.proc_name.to_lowercase())).copied();
            let param_sig_types: Vec<String> = proc_in_summary
                .parameters
                .iter()
                .map(|p| {
                    if p.is_out() {
                        return p.java_type.clone();
                    }
                    full_proc
                        .map(|fp| crate::generate::service::in_param_signature_type(p, fp).to_string())
                        .unwrap_or_else(|| crate::generate::service::boxed_to_primitive(&p.java_type).to_string())
                })
                .collect();
            global_proc_map.entry(method_name).or_default().push(crate::types::GlobalFnEntry {
                svc_var: format!("{}Service", svc_var),
                package: svc_pkg,
                params: proc_in_summary.parameters.clone(),
                return_type: proc_in_summary.return_type.clone(),
                is_function: proc_in_summary.is_function,
                param_sig_types,
            });
        }
    }

    let total: usize = packages.iter().map(|p| p.procedures.len()).sum();
    let mut idx = 0;

    // Issue #144 R1-R1 follow-up (PR #145 L0): custom types are a GLOBAL
    // namespace — `CREATE TYPE dept_summary` in one file must resolve
    // `v dept_summary` declarations in every other package (Python resolves
    // corpus-wide; Rust kept them per-package, leaving `Object vSummary`
    // and uncompilable `.compareTo` on raw Object reads). Resolve each
    // package's field %TYPE anchors up front, then union all custom types;
    // a package's own definition wins on name conflicts.
    let mut global_custom_types: HashMap<String, crate::types::CustomTypeInfo> = parsed.orphan_custom_types;
    // Orphan (procedure-less DDL file) types skip the per-package resolution
    // loop — resolve their %TYPE anchors here too so fields aren't stale.
    let _ = crate::analyze::resolve_custom_record_field_types(&mut global_custom_types, &ddl_schema);
    for pkg in packages.iter_mut() {
        let unresolved_anchors = crate::analyze::resolve_custom_record_field_types(&mut pkg.custom_types, &ddl_schema);
        for (tname, fname, sql) in unresolved_anchors {
            ctx.unresolved_calls.push(crate::types::UnresolvedCall {
                caller: pkg.package_name.clone(),
                callee: format!("{}.{}", tname, fname),
                caller_file: pkg.source_file.clone(),
                args: sql,
                hint: "%TYPE anchor unresolved — no DDL in sources and no column-name match; field stays Object".into(),
                caller_line: 0,
            });
        }
        for (name, ct) in &pkg.custom_types {
            global_custom_types.entry(name.clone()).or_insert_with(|| ct.clone());
        }
    }

    for pkg in &mut packages {
        let pkg_custom_types = pkg.custom_types.clone();
        // Per-package definitions override the global union on conflicts.
        let mut merged_custom_types = global_custom_types.clone();
        for (name, ct) in &pkg_custom_types {
            merged_custom_types.insert(name.clone(), ct.clone());
        }
        // Issue #124: package-level vars whose type is a custom collection /
        // record were extracted as `Object`; resolve them once here so both
        // per-procedure analysis and service generation see the real type.
        let mut pkg_vars = pkg.package_vars.clone();
        for vi in pkg_vars.values_mut() {
            if vi.java_type == "Object" {
                if let Some(ct) = crate::extract::find_custom_type(&pkg_custom_types, &vi.sql_type) {
                    vi.java_type = crate::extract::custom_type_java_type(ct);
                }
            }
        }
        pkg.package_vars = pkg_vars.clone();

        // Same P1-1 fix for the sibling-overload table (same-package calls
        // resolve arg coercion / OUT promotion against these param types).
        for p in &mut pkg.procedures {
            resolve_params(&mut p.parameters, &pkg.package_name);
        }
        let mut sibling_params: HashMap<String, Vec<Vec<_>>> = HashMap::new();
        let mut sibling_returns: HashMap<String, Vec<Option<String>>> = HashMap::new();
        for p in &pkg.procedures {
            let method_name = crate::naming::java_method_name(&p.proc_name);
            sibling_params.entry(method_name.clone()).or_default().push(p.parameters.clone());
            sibling_returns.entry(method_name).or_default().push(p.return_type.clone());
        }

        for proc in &mut pkg.procedures {
            proc.custom_types = merged_custom_types.clone();
            proc.package_vars = pkg_vars.clone();
            // Issue #136 corpus: `other_pkg.var` references need the OTHER
            // packages' package-var tables — proc.package_vars only holds
            // this package's (plus same-file spec leakage). Snapshot each
            // summary's vars with the same svc_var naming used for calls.
            proc.cross_pkg_vars = proc_summaries
                .iter()
                .map(|(sum_name, summary)| {
                    let class_name = crate::naming::package_to_classname(sum_name);
                    let mut c = class_name.chars();
                    let svc_var = match c.next() {
                        Some(f) => f.to_ascii_lowercase().to_string() + c.as_str(),
                        None => String::new(),
                    };
                    (sum_name.to_lowercase(), (format!("{}Service", svc_var), summary.package_vars.clone()))
                })
                .collect();
            proc.package_proc_params = sibling_params.clone();
            proc.package_proc_returns = sibling_returns.clone();
            proc.all_proc_params = global_proc_map.clone();
            idx += 1;
            crate::progress::progress_bar("Analyze", idx, total, &proc.name);

            if let Err(e) = crate::analyze::analyze_procedure(proc, &proc_summaries, ctx, &ddl_schema, debug) {
                errors.push(e);
            }
        }
        for proc in &mut pkg.procedures {
            // Issue #144 batch4b: fix statement-CALL OUT carrier inner-type
            // mismatches now that every promoted local's FINAL inner type is
            // known (must precede promote_out_local_vars' assignment rewrite
            // so `_outTmpN` writebacks stay `.set(...)` form).
            crate::analyze::fix_call_arg_carriers(proc, &proc_summaries);
            crate::analyze::promote_out_local_vars(proc);
            // 自包 `pkg.var :=` 写经 cross_pkg_var_info 降为 `this.<field> =`，
            // 绕过 statement.rs 的 written_package_vars 登记（var_base 是包
            // 限定名而非变量名）——文本扫描补回，避免 service 把可写包字段
            // 误标 `final`（issue #144 batch5 carrier: RptAddedFunction
            // outErrMsg 族）。
            if !proc.package_vars.is_empty() && !proc.java_logic_lines.is_empty() {
                let write_res: Vec<(regex::Regex, String)> = proc
                    .package_vars
                    .keys()
                    .map(|k| {
                        let camel = crate::naming::snake_to_camel(k);
                        (
                            regex::Regex::new(&format!(r"(?:\bthis\.)?\b{}\s*=(?:[^=]|$)", regex::escape(&camel)))
                                .unwrap(),
                            k.clone(),
                        )
                    })
                    .collect();
                let mut to_insert: Vec<String> = Vec::new();
                'lines: for line in &proc.java_logic_lines {
                    let t = line.trim_start();
                    if t.starts_with("//") || t.starts_with("/*") {
                        continue;
                    }
                    for (re, snake) in &write_res {
                        if !proc.written_package_vars.contains(snake) && re.is_match(line) {
                            to_insert.push(snake.clone());
                            // 同名字段只需命中一次即可，但继续扫其它行无意义——
                            // 直接记入后跳过该字段的重复检查由 contains 守卫。
                        }
                    }
                    if to_insert.len() == write_res.len() {
                        break 'lines;
                    }
                }
                proc.written_package_vars.extend(to_insert);
            }
        }
        crate::analyze::discover_cross_service_refs(pkg, &all_pkg_names);
        crate::analyze::collect_tobefix_warnings(pkg, ctx);
    }

    mark_externally_shared_vars(&mut packages);

    crate::progress::progress_done("Analyze", total);

    AnalyzedPackages {
        packages,
        summaries: parsed.summaries,
        warnings: parsed.warnings,
        skipped: parsed.skipped,
        errors,
        filter_dropped: parsed.filter_dropped,
    }
}

/// Issue #136 corpus: expr lowering emits `<pkg>Service.<var>` for
/// cross-package package-var reads (`pkg_inst_crossday_deal` shape). The
/// target field lives on ANOTHER service class, so `private static` would
/// not compile — collect every (package, var) pair actually referenced and
/// mark it on the defining `PackageInfo`; service generation emits `public`
/// for exactly those vars (minimal visibility widening, no blanket change).
fn mark_externally_shared_vars(packages: &mut [crate::types::PackageInfo]) {
    let re = regex::Regex::new(r"(\w+Service)\.([A-Za-z_]\w*)").unwrap();
    // pkg_name_lower → package_vars keys accessed from other packages.
    let mut accessed: std::collections::HashMap<String, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    for pkg in packages.iter() {
        for proc in &pkg.procedures {
            if proc.cross_pkg_vars.is_empty() {
                continue;
            }
            // svc_var → (pkg_key, vars) for THIS proc's cross-package table.
            let svc_lookup: std::collections::HashMap<
                &str,
                (&String, &std::collections::HashMap<String, crate::types::VarInfo>),
            > = proc.cross_pkg_vars.iter().map(|(k, (s, v))| (s.as_str(), (k, v))).collect();
            let mut hits: Vec<(String, String)> = Vec::new();
            for line in proc.java_logic_lines.iter().chain(proc.local_var_defaults.values()) {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                for cap in re.captures_iter(line) {
                    let svc = &cap[1];
                    let Some(&(pkg_key, vars)) = svc_lookup.get(svc) else { continue };
                    let field = &cap[2];
                    // Match the emitted camelCase field back to its snake_case
                    // package_vars key (same normalization as the accessors).
                    if let Some(var_key) =
                        vars.keys().find(|k| crate::naming::snake_to_camel(k.as_str()).eq_ignore_ascii_case(field))
                    {
                        hits.push((pkg_key.clone(), var_key.clone()));
                    }
                }
            }
            for (pkg_key, var_key) in hits {
                accessed.entry(pkg_key).or_default().insert(var_key);
            }
        }
    }
    if accessed.is_empty() {
        return;
    }
    for pkg in packages.iter_mut() {
        if let Some(vars) = accessed.remove(&pkg.package_name.to_lowercase()) {
            pkg.externally_shared_vars = vars;
        }
    }
}

/// Issue #151: find `{Pkg}Service.method(...)` calls whose target routine is
/// not among the analyzed packages (excluded by the filter closure) — the
/// generated Java would not compile. Returns (caller_pkg, caller_proc,
/// target_pkg, method).
fn detect_missing_service_calls(analyzed: &AnalyzedPackages) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    for pkg in &analyzed.packages {
        for proc in &pkg.procedures {
            for call in &proc.service_calls {
                if call.package_name.is_empty() {
                    continue;
                }
                let Some(target) = analyzed
                    .packages
                    .iter()
                    .find(|p| p.package_name.to_lowercase() == call.package_name.to_lowercase())
                else {
                    continue; // target package not in sources at all → TOBEFIX stub
                };
                let exists = target.procedures.iter().any(|p| {
                    p.proc_name == call.method_name || crate::naming::java_method_name(&p.proc_name) == call.method_name
                });
                if !exists {
                    out.push((
                        pkg.package_name.clone(),
                        proc.proc_name.clone(),
                        call.package_name.clone(),
                        call.method_name.clone(),
                    ));
                }
            }
        }
    }
    out
}

#[allow(clippy::type_complexity)]
fn phase3_generate(
    analyzed: &mut AnalyzedPackages,
    config: &AppConfig,
    _incremental: &IncrementalState,
    sql_files: &[PathBuf],
    debug: bool,
) -> (
    Vec<String>,
    usize,
    usize,
    Vec<ConversionError>,
    Vec<crate::generate::itest::ItestAssertionGap>,
    Vec<crate::generate::mapper::DynTablePlaceholder>,
    Vec<crate::sql_fn_dep::SqlFnDependency>,
) {
    let base_package = config.base_package_or_default();
    let output_dir_str = config.output_dir_or_default();
    let output_dir = std::path::Path::new(&output_dir_str);
    let mut generated = Vec::new();
    let mut errors = Vec::new();
    let mut test_count = 0usize;
    let mut itest_count = 0usize;
    let mut itest_assertion_gaps: Vec<crate::generate::itest::ItestAssertionGap> = Vec::new();
    let mut dyn_table_items: Vec<crate::generate::mapper::DynTablePlaceholder> = Vec::new();

    let encoding_name = config.encoding_or_default();
    let encoding = encoding_rs::Encoding::for_label(encoding_name.as_bytes()).unwrap_or(encoding_rs::UTF_8);

    match crate::generate::skeleton::write_skeleton_files(output_dir, config, &base_package, encoding) {
        Ok(files) => generated.extend(files),
        Err(e) => {
            errors.push(ConversionError::Io { path: output_dir.to_string_lossy().into_owned(), message: e.to_string() })
        }
    }

    let itest_mode =
        config.integration_test.as_ref().and_then(|it| it.mode.as_deref()).unwrap_or("testcontainers").to_string();

    // Issue #153 r7-1: mapper-SQL → DB function dependencies. Resolved once
    // against function definitions in `sources` (+ filter-dropped packages);
    // deployable DDL is emitted into itest-functions.sql / db/functions.sql and
    // non-deployable callees disable the owning ITs (FUNCTION_DEPLOYMENT_GAP).
    let sql_fn_deps = if config.integration_test.as_ref().and_then(|it| it.enabled).unwrap_or(false) {
        let ddl_schema = crate::generate::itest::parse_table_ddl(sql_files);
        crate::sql_fn_dep::analyze(&analyzed.packages, &analyzed.filter_dropped, &ddl_schema)
    } else {
        crate::sql_fn_dep::SqlFnDeps::default()
    };

    let schema_map = if config.integration_test.as_ref().and_then(|it| it.enabled).unwrap_or(false) {
        Some(crate::generate::itest::build_full_schema_map(&analyzed.packages, sql_files))
    } else {
        None
    };

    if let Some(schema_map_ref) = &schema_map {
        let _ = schema_map_ref;
        if let Err(e) = crate::generate::itest::write_abstract_integration_test(output_dir, &base_package, encoding) {
            errors.push(ConversionError::Io {
                path: output_dir.to_string_lossy().into_owned(),
                message: format!("write_abstract_integration_test: {}", e),
            });
        }

        if let Err(e) = crate::generate::itest::write_itest_schema_sql(
            output_dir,
            &analyzed.packages,
            schema_map_ref,
            &itest_mode,
            encoding,
            &sql_fn_deps,
        ) {
            errors.push(ConversionError::Io {
                path: output_dir.to_string_lossy().into_owned(),
                message: format!("write_itest_schema_sql: {}", e),
            });
        }
    }

    let total = analyzed.packages.len();
    let all_packages: Vec<_> = analyzed.packages.clone();
    // Issue #145 B3: 预计算全量包级注入图与 SCC，构造器循环依赖边标 @Lazy。
    let all_injections: std::collections::HashMap<String, std::collections::HashMap<String, String>> = analyzed
        .packages
        .iter()
        .map(|p| (p.package_name.clone(), crate::generate::service::collect_service_injections(p)))
        .collect();
    let lazy_injections = crate::generate::service::cyclic_lazy_injections(&analyzed.packages, &all_injections);
    for (idx, pkg) in analyzed.packages.iter_mut().enumerate() {
        let n = idx + 1;
        crate::progress::progress_bar("Generate", n, total, &pkg.package_name);

        let empty_inj = std::collections::HashMap::new();
        let service_injections = all_injections.get(&pkg.package_name).unwrap_or(&empty_inj);
        let empty_lazy = std::collections::HashSet::new();
        let lazy_vars = lazy_injections.get(&pkg.package_name).unwrap_or(&empty_lazy);

        // Service class first — it populates extra_mapper_methods for nextval/currval stubs
        match crate::generate::service::write_service_class(
            output_dir,
            pkg,
            &base_package,
            service_injections,
            lazy_vars,
            encoding,
            debug,
            &config.transaction_mode_or_default(),
        ) {
            Ok(name) => generated.push(format!("{}.java", name)),
            Err(e) => {
                errors.push(ConversionError::Io {
                    path: pkg.package_name.clone(),
                    message: format!("write_service_class: {}", e),
                });
                continue;
            }
        }

        if let Err(e) = crate::generate::mapper::write_mapper_interface(output_dir, pkg, &base_package, encoding) {
            errors.push(ConversionError::Io {
                path: pkg.package_name.clone(),
                message: format!("write_mapper_interface: {}", e),
            });
            continue;
        }

        let mapper_stmts = match crate::generate::mapper::write_mapper_xml(output_dir, pkg, &base_package, encoding) {
            Ok((_, stmts, dyn_items)) => {
                dyn_table_items.extend(dyn_items);
                stmts
            }
            Err(e) => {
                errors.push(ConversionError::Io {
                    path: pkg.package_name.clone(),
                    message: format!("write_mapper_xml: {}", e),
                });
                continue;
            }
        };

        // Issue #128: surface @Param/placeholder mismatches at generation
        // time instead of as runtime BindingExceptions.
        analyzed.warnings.extend(crate::generate::mapper::mapper_param_mismatches(pkg, &mapper_stmts));

        if let Err(e) = crate::generate::test::write_service_test(
            output_dir,
            pkg,
            &base_package,
            service_injections,
            &all_packages,
            encoding,
            &config.transaction_mode_or_default(),
        ) {
            errors.push(ConversionError::Io {
                path: pkg.package_name.clone(),
                message: format!("write_service_test: {}", e),
            });
        } else {
            test_count += 1;
        }

        if let Some(sm) = schema_map.as_ref() {
            match crate::generate::itest::write_itest_class(
                output_dir,
                pkg,
                &base_package,
                service_injections,
                &all_packages,
                sm,
                encoding,
                &itest_mode,
                &sql_fn_deps,
            ) {
                Err(e) => errors.push(ConversionError::Io {
                    path: pkg.package_name.clone(),
                    message: format!("write_itest_class: {}", e),
                }),
                Ok((_, mut gaps)) => {
                    itest_count += 1;
                    itest_assertion_gaps.append(&mut gaps);
                }
            }
        }
    }

    crate::progress::progress_done("Generate", analyzed.packages.len());

    (generated, test_count, itest_count, errors, itest_assertion_gaps, dyn_table_items, sql_fn_deps.deps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PackageInfo;
    use std::collections::{HashMap, HashSet};

    fn pkg(name: &str) -> PackageInfo {
        PackageInfo {
            package_name: name.into(),
            procedures: Vec::new(),
            table_refs: HashSet::new(),
            package_vars: HashMap::new(),
            externally_shared_vars: Default::default(),
            source_file: String::new(),
            source_files: Vec::new(),
            comments: Vec::new(),
            java_package: "com.example".into(),
            custom_types: HashMap::new(),
            extra_mapper_methods: Vec::new(),
            excluded_procedures: Vec::new(),
        }
    }

    fn artifact_paths(output_dir: &std::path::Path, base_package: &str, class: &str) -> Vec<std::path::PathBuf> {
        let jp = base_package.replace('.', "/");
        vec![
            output_dir.join(format!("src/main/java/{jp}/service/{class}Service.java")),
            output_dir.join(format!("src/main/java/{jp}/mapper/{class}Mapper.java")),
            output_dir.join(format!("src/main/resources/mapper/{class}Mapper.xml")),
            output_dir.join(format!("src/test/java/{jp}/service/{class}ServiceTest.java")),
        ]
    }

    fn touch_all(paths: &[std::path::PathBuf]) {
        for p in paths {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
    }

    /// Manifest recorded `BIGFUND.PKG_X` but the merged PackageInfo survived as
    /// `bigfund.pkg_x` — same emitted class `X`. Cleanup must not delete the
    /// live package's artifacts.
    #[test]
    fn stale_cleanup_preserves_case_variant_of_live_package() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path();
        let base = "com.example";
        // class name for both spellings is "X"
        let paths = artifact_paths(out, base, "X");
        touch_all(&paths);

        let packages = vec![pkg("bigfund.pkg_x")];
        let old: HashSet<String> = ["BIGFUND.PKG_X".to_string()].into_iter().collect();
        clean_stale_package_files(out, &packages, &old, base);

        for p in &paths {
            assert!(p.exists(), "live package artifact must survive: {}", p.display());
        }
    }

    /// Control case: a package truly absent from the current set is removed.
    #[test]
    fn stale_cleanup_removes_truly_stale_package() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path();
        let base = "com.example";
        let paths = artifact_paths(out, base, "Gone");
        touch_all(&paths);

        let packages = vec![pkg("bigfund.pkg_x")];
        let old: HashSet<String> = ["bigfund.pkg_gone".to_string()].into_iter().collect();
        clean_stale_package_files(out, &packages, &old, base);

        for p in &paths {
            assert!(!p.exists(), "stale artifact must be removed: {}", p.display());
        }
    }

    #[test]
    fn shim_field_java_type_resolves_array_element() {
        // Review P2-H: `integer[]` must become List<Integer>, not the
        // element-erasing List<String> that sql_type_to_java produces.
        assert_eq!(shim_field_java_type("integer[]"), "java.util.List<Integer>");
        assert_eq!(shim_field_java_type("text[]"), "java.util.List<String>");
        assert_eq!(shim_field_java_type("numeric[]"), "java.util.List<java.math.BigDecimal>");
        assert_eq!(shim_field_java_type("varchar2"), "String");
        assert_eq!(shim_field_java_type("java.util.List<Long>"), "java.util.List<Long>");
    }

    /// Issue #136: schema-qualified `END schema.pkg;` used to defeat the
    /// package-body parser (spec swallowed the body → 0 packages, silent).
    /// ogsql-parser v0.11.1 fixed the parser; the package must now extract.
    #[test]
    fn schema_qualified_end_name_extracts_package() {
        let tmp = tempfile::tempdir().unwrap();
        let sql_path = tmp.path().join("b-xml.sql");
        std::fs::write(
            &sql_path,
            "CREATE OR REPLACE PACKAGE REPRO.PKG_XMLDOM AS\n  FUNCTION f(p_node IN DBE_XMLDOM.DOMNODE) RETURN VARCHAR2;\nEND REPRO.PKG_XMLDOM;\n/\nCREATE OR REPLACE PACKAGE BODY REPRO.PKG_XMLDOM AS\n  FUNCTION f(p_node IN DBE_XMLDOM.DOMNODE) RETURN VARCHAR2 IS\n  BEGIN\n    RETURN NULL;\n  END f;\nEND REPRO.PKG_XMLDOM;\n/\n",
        )
        .unwrap();
        let mut incremental = IncrementalState::new(tmp.path().join("out"), false);
        incremental.initialize().unwrap();
        let parsed = phase1_parse(&[sql_path], &AppConfig::default(), &mut incremental);
        assert_eq!(parsed.packages.len(), 1, "schema-qualified END must extract the package: {:?}", parsed.warnings);
        assert!(parsed.warnings.iter().all(|w| !w.contains("0 packages")));
    }

    /// Issue #136: input that parses into statements but extracts zero
    /// packages must surface a WARNING instead of silently emitting a
    /// skeleton-only project.
    #[test]
    fn zero_package_extraction_emits_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let sql_path = tmp.path().join("select_only.sql");
        std::fs::write(&sql_path, "SELECT 1 FROM dual;\n").unwrap();
        let mut incremental = IncrementalState::new(tmp.path().join("out"), false);
        incremental.initialize().unwrap();
        let parsed = phase1_parse(&[sql_path], &AppConfig::default(), &mut incremental);
        assert!(parsed.packages.is_empty());
        assert!(
            parsed.warnings.iter().any(|w| w.contains("0 packages")),
            "expected silent-drop WARNING, got: {:?}",
            parsed.warnings
        );
    }
}
