use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use clap::Parser;

use fluxgauss::config;
use fluxgauss::incremental::IncrementalState;
use fluxgauss::pipeline;

const VERSION: &str = env!("CARGO_PKG_VERSION");

const LOGO: &str = r#"

███████╗██╗     ██╗   ██╗██╗  ██╗     ██████╗  █████╗ ██╗   ██╗███████╗███████╗
██╔════╝██║     ██║   ██║╚██╗██╔╝    ██╔════╝ ██╔══██╗██║   ██║██╔════╝██╔════╝
█████╗  ██║     ██║   ██║ ╚███╔╝     ██║  ███╗███████║██║   ██║███████╗███████╗
██╔══╝  ██║     ██║   ██║ ██╔██╗     ██║   ██║██╔══██║██║   ██║╚════██║╚════██║
██║     ███████╗╚██████╔╝██╔╝ ██╗    ╚██████╔╝██║  ██║╚██████╔╝███████║███████║
╚═╝     ╚══════╝ ╚═════╝ ╚═╝  ╚═╝     ╚═════╝ ╚═╝  ╚═╝ ╚═════╝ ╚══════╝╚══════╝

  PL/pgSQL → Spring Boot / MyBatis
"#;

#[derive(Parser)]
#[command(name = "fluxgauss", version = VERSION)]
#[command(about = "PL/pgSQL → Spring Boot/MyBatis Java 转换器")]
struct Cli {
    #[arg(short = 'c', long = "config")]
    config: Option<PathBuf>,

    #[arg(short = 'o', long = "output")]
    output: Option<PathBuf>,

    #[arg(short = 's', long = "sources", num_args = 1..)]
    sources: Vec<PathBuf>,

    #[arg(long = "full")]
    full: bool,

    #[arg(long = "resume")]
    resume: bool,

    #[arg(long = "report")]
    report: Option<PathBuf>,

    #[arg(long = "skip-validate", default_value_t = false)]
    skip_validate: bool,

    #[arg(long = "encoding", default_value = "utf-8")]
    encoding: String,

    #[arg(long = "debug", default_value_t = false)]
    debug: bool,

    /// Issue #149: default behavior fails the conversion on critical
    /// unresolved calls; passing this flag degrades them to report-only.
    #[arg(long = "allow-unresolved", default_value_t = false)]
    allow_unresolved: bool,

    #[arg(long = "mcp", default_value_t = false)]
    mcp: bool,
}

fn main() {
    let cli = Cli::parse();

    if cli.mcp {
        match std::process::Command::new("fluxgauss-mcp")
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .spawn()
        {
            Ok(mut child) => {
                let status = child.wait().unwrap_or_else(|e| {
                    eprintln!("Failed to wait for fluxgauss-mcp process: {}", e);
                    std::process::exit(1);
                });
                std::process::exit(status.code().unwrap_or(1));
            }
            Err(e) => {
                eprintln!("Error: Could not start fluxgauss-mcp binary: {}", e);
                eprintln!();
                eprintln!("  The fluxgauss-mcp binary is required for --mcp mode.");
                eprintln!("  Build it with:  cargo build -p fluxgauss-mcp");
                eprintln!("  Or run the MCP server directly: cargo run -p fluxgauss-mcp");
                std::process::exit(1);
            }
        }
    }

    println!("{}", LOGO);

    match run(cli) {
        Ok(()) => {}
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    }
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    let config_path_str = cli.config.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "CLI mode".into());

    let (mut config, mut sql_files, output_dir) = resolve_inputs(&cli)?;

    // ── dependency_graph: codeweb file-level closure (#120) ──
    if fluxgauss::depgraph::is_enabled(&config) {
        apply_dependency_graph(&config, &mut sql_files)?;
    }

    // CLI --encoding takes precedence over config file
    if cli.encoding != "utf-8" {
        config.encoding = Some(cli.encoding.clone());
    }

    let base_package = config.base_package_or_default();
    println!("  Output:     {}", output_dir);
    println!("  Config:     {}", config_path_str);
    println!("  Package:    {}", base_package);
    println!("  Input:      {} SQL file(s)", sql_files.len());

    if cli.debug {
        println!("  🔧 Debug mode enabled — SQL source annotations will be injected");
    }

    if sql_files.is_empty() {
        eprintln!("No valid source files. Exiting.");
        std::process::exit(1);
    }

    let mut incremental = IncrementalState::new(&output_dir, cli.full);
    incremental.initialize()?;

    let mut log = fluxgauss::logging::ConversionLog::new(&output_dir)?;
    log.log(&format!("Output: {}", output_dir));
    log.log(&format!("Config: {}", config_path_str));
    log.log(&format!("Input: {} SQL file(s)", sql_files.len()));

    // ── Phase 0: Validate SQL syntax ──
    if !cli.skip_validate {
        let validate_result = pipeline::phase0_validate(&sql_files);
        log.log(&format!(
            "Validate: {} error(s), {} warning(s) across {} file(s)",
            validate_result.error_file_count,
            validate_result.warning_file_count,
            sql_files.len()
        ));

        for file_result in &validate_result.file_results {
            if !file_result.errors.is_empty() {
                log.log(&format!("  ❌ {} — {} error(s)", file_result.basename, file_result.errors.len()));
            } else if !file_result.warnings.is_empty() {
                log.log(&format!("  ⚠ {} — {} warning(s)", file_result.basename, file_result.warnings.len()));
            } else {
                log.log(&format!("  ✅ {} OK", file_result.basename));
            }
        }

        if validate_result.has_errors() {
            println!();
            println!("  ⚠ {} file(s) have syntax errors:", validate_result.error_file_count);
            for file_result in &validate_result.file_results {
                if file_result.errors.is_empty() {
                    continue;
                }
                println!("    📄 {} — {} error(s):", file_result.basename, file_result.errors.len());
                for err in file_result.errors.iter().take(10) {
                    println!("       {}", format_validate_error(err));
                }
                if file_result.errors.len() > 10 {
                    println!("       ... and {} more", file_result.errors.len() - 10);
                }
            }
            println!();

            if std::io::stdin().is_terminal() {
                print!("  是否继续转换？语法错误可能导致转换结果不准确。[y/N] ");
                let _ = std::io::stdout().flush();
                let mut answer = String::new();
                match std::io::stdin().read_line(&mut answer) {
                    Ok(_) => {
                        let ans = answer.trim().to_lowercase();
                        if ans != "y" && ans != "yes" {
                            println!("  用户取消转换。请修复语法错误后重试。");
                            let _ = log.close();
                            std::process::exit(1);
                        }
                        log.log("  用户选择继续转换（忽略语法错误）");
                    }
                    Err(_) => {
                        println!("  用户取消转换。");
                        let _ = log.close();
                        std::process::exit(1);
                    }
                }
            } else {
                println!("  ❌ 非交互模式检测到语法错误，自动中止。使用 --skip-validate 跳过校验。");
                let _ = log.close();
                std::process::exit(1);
            }
        }
    }

    let result = pipeline::run_pipeline(&sql_files, &config, &mut incremental, cli.debug);

    let total_packages = result.packages.len();
    let total_procedures: usize = result.packages.iter().map(|p| p.procedures.len()).sum();
    let total_generated = result.generated_files.len();

    // Issue #151: routines calling missing callees — codegen emits a
    // compilable TOBEFIX stub for these (the merged codegen only emits hard
    // calls when the callee resolves), so they are reported in the graded
    // list instead of failing the conversion. Compile-breaking would only
    // occur if a callee resolved to a Java call target that is never
    // generated; the DG file-level fallback absorbs that class.
    if !result.filter_missing_callees.is_empty() {
        println!(
            "  ⚠ procedure_filter: AST 闭包不完整 — {} 处 callee 在已解析存过集中不存在（生成 TOBEFIX stub，全量计入报告分级清单）：",
            result.filter_missing_callees.len()
        );
        for m in &result.filter_missing_callees {
            println!(
                "    - {} :: {} → callee `{}`{}",
                m.caller_pkg,
                m.caller_proc,
                m.callee,
                if m.compile_breaking { " [编译破坏级]" } else { "" }
            );
        }
    }

    // Issue #136 batch-4 F7: sources that parse but yield zero procedures
    // (missing files, wrong dialect, skeleton output) must not exit 0 —
    // that is a silent false-pass.
    if total_procedures == 0 {
        println!("  ❌ 转换未产生任何过程（源文件缺失或全部被跳过），中止。请检查 sources 配置与 SQL 内容。");
        let _ = log.close();
        std::process::exit(1);
    }

    log.log(&format!("Done! {} packages, {} procedures, {} files", total_packages, total_procedures, total_generated));

    println!();
    println!("  Done!");
    println!("    Packages:    {}", total_packages);
    println!("    Procedures:  {}", total_procedures);
    println!("    DML stmts:   {} (extracted as iBatis mapper methods)", result.total_dml);
    println!("    Cross-calls: {}", result.total_cross_calls);
    println!("    Test files:  {} (generated unit tests)", result.test_file_count);

    let itest_enabled = config.integration_test.as_ref().and_then(|it| it.enabled).unwrap_or(false);
    if itest_enabled {
        let itest_mode =
            config.integration_test.as_ref().and_then(|it| it.mode.clone()).unwrap_or_else(|| "remote".into());
        println!("    IT files:    {} (generated integration tests, {} mode)", result.itest_file_count, itest_mode);
    }

    // Issue #153 r3-A: effective-oracle scan of generated tests — an
    // assertion only counts when enabled and ungated (assumeTrue/Disabled
    // turn it into a skip, not a failure). Computed once; reused for the
    // report below.
    let test_oracle = fluxgauss::test_oracle::scan_test_oracle(&output_dir);
    {
        let pct = |s: &fluxgauss::test_oracle::OracleStats| {
            if s.enabled_methods == 0 {
                0.0
            } else {
                100.0 * s.methods_with_unguarded as f64 / s.enabled_methods as f64
            }
        };
        println!(
            "    Oracle (unit): {}/{} enabled methods w/ unguarded assert ({:.0}%), {} unguarded / {} gated asserts",
            test_oracle.unit.methods_with_unguarded,
            test_oracle.unit.enabled_methods,
            pct(&test_oracle.unit),
            test_oracle.unit.unguarded_asserts,
            test_oracle.unit.gated_asserts,
        );
        println!(
            "    Oracle (itest): {}/{} enabled methods w/ unguarded assert ({:.0}%), {} unguarded / {} gated asserts",
            test_oracle.itest.methods_with_unguarded,
            test_oracle.itest.enabled_methods,
            pct(&test_oracle.itest),
            test_oracle.itest.unguarded_asserts,
            test_oracle.itest.gated_asserts,
        );
        let mut dist: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        let mut gated_m = 0usize;
        for m in &test_oracle.methods {
            if let Some(r) = &m.disabled_reason {
                *dist.entry(fluxgauss::test_oracle::disabled_bucket(r)).or_default() += 1;
            } else if m.is_itest && m.gating_assumes > 0 {
                gated_m += 1;
            }
        }
        println!(
            "    Skipped dist: assumption-gated {} | @Disabled fail-closed {} | unresolved-stub {} | while-loop {} | other {}",
            gated_m,
            dist.get("disabled_fail_closed").copied().unwrap_or(0),
            dist.get("disabled_unresolved_stub").copied().unwrap_or(0),
            dist.get("disabled_while_loop").copied().unwrap_or(0),
            dist.get("disabled_other").copied().unwrap_or(0),
        );
    }

    println!("    Skipped:     {} (non-procedure SQL)", result.skipped.len());

    if !result.unresolved_calls.is_empty() {
        println!("    Unresolved:  {} (cross-package calls, 详见转换报告)", result.unresolved_calls.len());
        for call in &result.unresolved_calls {
            log.log(&format!(
                "    Unresolved call: {} -> {} (args: {}) [{}] — {}",
                call.caller, call.callee, call.args, call.caller_file, call.hint
            ));
        }
    }

    if result.stub_count > 0 {
        println!("    Stubs:       {} (需人工审查, 详见转换报告)", result.stub_count);
    }

    if !result.errors.is_empty() {
        println!("\n  ── Errors ({} total) ──", result.errors.len());
        for err in &result.errors {
            println!("  ✗ {}", err);
        }
    }

    // ── Issue #149: structured severity list ──
    // seed resolution: the procedure_filter entry that pulled the caller in
    let filter_entries: Vec<String> = config.procedure_filter.clone().unwrap_or_default();
    let seed_for = |caller: &str| -> String {
        let caller_l = caller.to_lowercase();
        for e in &filter_entries {
            let e_l = e.to_lowercase();
            let tail = e_l.rsplit(':').next().unwrap_or(&e_l).to_string();
            let last = tail.split('.').next_back().unwrap_or("").to_string();
            if caller_l.contains(&last) {
                return e.clone();
            }
        }
        "-".to_string()
    };
    let mut severity_items: Vec<fluxgauss::report::SeverityItem> = Vec::new();
    // unreachable branch scan (#149-3): TOBEFIX markers and if(false) in
    // generated Java — the fail-open semantics stay (9338f27) but every
    // occurrence must land in the graded list.
    severity_items.extend(scan_unreachable_branches(&output_dir));
    for gap in &result.it_assertion_gaps {
        let is_drift = gap.category == "fixture_schema_drift";
        let is_not_migrated = gap.category == "not_migrated";
        severity_items.push(fluxgauss::report::SeverityItem {
            kind: gap.category.into(),
            seed: seed_for(&format!("{}.{}", gap.package, gap.proc_name)),
            caller: format!("{}.{}", gap.package, gap.proc_name),
            callee: if is_not_migrated { gap.callee.clone() } else { "-".into() },
            file: gap.source_file.clone(),
            line: gap.line,
            note: if is_drift {
                format!("FIXTURE_SCHEMA_DRIFT — {}", gap.detail)
            } else if is_not_migrated {
                // detail already carries the "NOT MIGRATED — …" prefix.
                gap.detail.clone()
            } else if gap.detail.is_empty() {
                "IT ASSERTION MISSING — 集成测试无法生成有效断言".into()
            } else {
                format!("IT ASSERTION MISSING — {}", gap.detail)
            },
        });
    }
    // Issue #153 r3-C: dynamic table-name/fragment `${}` audit — bound
    // placeholders stay (runnable-with-binding), unbound ones were stubbed.
    for item in &result.dyn_table_items {
        let pos = if item.table_position { "表名位置" } else { "片段位置" };
        severity_items.push(fluxgauss::report::SeverityItem {
            kind: "dynamic_table_name".into(),
            seed: seed_for(&format!("{}.{}", item.package, item.proc)),
            caller: format!("{}.{}", item.package, item.proc),
            callee: format!("${{{}}}", item.var),
            file: format!(
                "src/main/resources/mapper/{}Mapper.xml",
                fluxgauss::naming::package_to_classname(&item.package)
            ),
            line: 0,
            note: if item.bound {
                format!("dynamic_table_name — {} ${{{}}} @Param 绑定且 Service 已赋值，保留（runnable-with-binding，{}）", pos, item.var, item.method_id)
            } else {
                format!("dynamic_table_name — {} ${{{}}} 无绑定/未赋值 → fidelityStub __fluxgauss_unresolved_table_name__（{}）", pos, item.var, item.method_id)
            },
        });
    }
    // Issue #153 r7-1: sql_function_dependency — every mapper-SQL → DB
    // function call is graded: deployable DDL (emitted to itest-functions.sql +
    // db/functions.sql) or FUNCTION_DEPLOYMENT_GAP (owning IT @Disabled).
    for dep in &result.sql_fn_deps {
        severity_items.push(fluxgauss::report::SeverityItem {
            kind: "sql_function_dependency".into(),
            seed: seed_for(&dep.caller),
            caller: dep.caller.clone(),
            callee: dep.display.clone(),
            file: dep.source_file.clone(),
            line: 0,
            note: if dep.deployable {
                format!(
                    "sql_function_dependency — deployed → itest-functions.sql + db/functions.sql（mapper {}）",
                    dep.mapper_methods
                )
            } else {
                format!("FUNCTION_DEPLOYMENT_GAP — {}（mapper {}）", dep.gap_reason, dep.mapper_methods)
            },
        });
    }
    for m in &result.filter_missing_callees {
        severity_items.push(fluxgauss::report::SeverityItem {
            kind: "unresolved_call".into(),
            seed: seed_for(&format!("{}.{}", m.caller_pkg, m.caller_proc)),
            caller: format!("{}::{}", m.caller_pkg, m.caller_proc),
            callee: m.callee.clone(),
            file: m.caller_file.clone(),
            line: 0,
            note: if m.compile_breaking {
                "procedure_filter 闭包缺失 callee（编译破坏级，#151）".into()
            } else {
                "procedure_filter 闭包缺失 callee — 定义包不在 sources，生成 TOBEFIX stub（#151）".into()
            },
        });
    }

    // Issue #149-2: critical unresolved calls fail the conversion by
    // default; --allow-unresolved degrades them to report-only.
    // "Critical" = a genuinely missing *procedure* (package-registered
    // name absent, or a user-package callee whose defining package is not
    // in sources). Builtin/extension functions and object-type methods
    // (gen_random_uuid, XMLTYPE.*, ST_*) are tolerated — report-only.
    let registered_pkgs: std::collections::HashSet<String> =
        result.packages.iter().map(|p| p.package_name.to_lowercase()).collect();
    let critical = |hint: &str, callee: &str| -> bool {
        if hint.contains("procedure not found in package") {
            return true;
        }
        if hint.contains("函数/名称未解析") {
            // qualified callee with a user-package hint that is not among
            // the parsed packages → defining package missing from sources
            if let Some((pkg_part, _)) = callee.rsplit_once('.') {
                let pkg = pkg_part.rsplit('.').next_back().unwrap_or(pkg_part);
                let pl = pkg.to_lowercase();
                if pl.starts_with("pkg") && !registered_pkgs.contains(&pl) {
                    let system_prefixes = ["DBE_", "DBMS_", "UTL_", "CTX_", "ORD_", "APEX_", "WWV_", "DBS_"];
                    return !system_prefixes.iter().any(|p| pkg.to_uppercase().starts_with(p));
                }
            }
        }
        false
    };
    let critical_unresolved: Vec<_> = result.unresolved_calls.iter().filter(|c| critical(&c.hint, &c.callee)).collect();
    for call in &result.unresolved_calls {
        severity_items.push(fluxgauss::report::SeverityItem {
            kind: "unresolved_call".into(),
            seed: seed_for(&call.caller),
            caller: call.caller.clone(),
            callee: call.callee.clone(),
            file: call.caller_file.clone(),
            line: call.caller_line,
            note: call.hint.clone(),
        });
    }
    for pkg in &result.packages {
        for proc in &pkg.procedures {
            if proc.is_stub() {
                severity_items.push(fluxgauss::report::SeverityItem {
                    kind: "silent_stub".into(),
                    seed: seed_for(&format!("{}.{}", pkg.package_name, proc.proc_name)),
                    caller: format!("{}.{}", pkg.package_name, proc.proc_name),
                    callee: "-".into(),
                    file: proc.source_file.clone(),
                    line: proc.source_start_line,
                    note: "silent stub — 复杂 PL/pgSQL 模式降级为 stub，需人工审查".into(),
                });
            }
        }
    }

    // Issue #153: critical unresolved calls hard-fail the conversion by
    // default — the generated TOBEFIX/UnsupportedOperationException stubs
    // preserve compilability but silently change runtime semantics, so the
    // caller must explicitly acknowledge with --allow-unresolved. The
    // graded severity list is still written to the report before exiting.
    let critical_unresolved_count = critical_unresolved.len();
    let mut unresolved_hard_fail = false;
    if !critical_unresolved.is_empty() {
        if cli.allow_unresolved {
            println!();
            println!(
                "  ⚠ --allow-unresolved: {} 处未解析关键调用按 TOBEFIX stub 降级（全量已列入报告分级清单）",
                critical_unresolved.len()
            );
        } else {
            println!();
            println!(
                "  ❌ 存在 {} 处未解析关键调用 — 已全量列入转换报告分级清单（seed/caller/callee/文件:行号）：",
                critical_unresolved.len()
            );
            for call in critical_unresolved.iter().take(10) {
                println!("    - {} → {} ({}:{})", call.caller, call.callee, call.caller_file, call.caller_line);
            }
            if critical_unresolved.len() > 10 {
                println!("    ... and {} more", critical_unresolved.len() - 10);
            }
            println!("    确认接受降级语义请加 --allow-unresolved。");
            unresolved_hard_fail = true;
        }
    }

    let mut report = fluxgauss::report::build_report(
        &result.packages,
        result.skipped,
        result.warnings,
        result.unresolved_calls,
        result.stub_count,
        &config_path_str,
        &output_dir,
        sql_files.len(),
        &result.filter_dropped_packages,
        severity_items,
    );
    report.procedure_filter = config.procedure_filter.clone().unwrap_or_default();
    report.unmatched_filter = result.filter_unmatched.clone();

    // Issue #153 r3-A/B: effective-oracle scan of the generated tests plus
    // per-seed IT gate status — both feed the report's 测试有效性 section.
    // `test_oracle` was already computed for the banner above.
    report.itest_seed_status = build_itest_seed_status(&result.packages, &filter_entries, &test_oracle);
    report.unit_seed_status = build_unit_seed_status(&result.packages, &filter_entries, &test_oracle);
    // Issue #153 r6-3: executed oracle — surefire/failsafe XML from the
    // last mvn run, joined with the static scan for the executed-oracle
    // rate (dual口径 vs the static scan above).
    let mut executed_oracle = fluxgauss::test_oracle::scan_executed_reports(&output_dir);
    executed_oracle.join_static_oracle(&test_oracle);
    report.test_oracle = Some(test_oracle);
    report.executed_oracle = Some(executed_oracle);

    // Issue #156-#159 r5: mechanical code-fix metrics for the report.
    report.code_fixes = Some(scan_code_fix_metrics(
        std::path::Path::new(&output_dir),
        &result.packages,
        &config.transaction_mode_or_default(),
    ));

    // Issue #153 r6-5: 未迁移范围 — residual markers in generated services.
    report.unmigrated_scope =
        Some(fluxgauss::unmigrated::scan_unmigrated_scope(std::path::Path::new(&output_dir), &result.packages));

    // Issue #153 r7-1: mapper-SQL → DB function dependency inventory.
    report.sql_fn_deps = result.sql_fn_deps.clone();

    let report_paths = report.save_auto(std::path::Path::new(&output_dir));

    if let Some(report_path) = &cli.report {
        if report.save(report_path).is_ok() {
            println!("  Report:     {}", report_path.display());
        }
    }

    let log_latest = log.latest_log_path().to_path_buf();
    let _ = log.close();
    println!("\n    详细处理日志: {}", log_latest.display());

    if !report_paths.is_empty() {
        println!("\n  📄 转换报告:");
        for p in &report_paths {
            println!("    - {}", p);
        }
        println!("    - {}", log_latest.display());
    }

    let abs_output = std::path::Path::new(&output_dir)
        .canonicalize()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| output_dir.clone());
    println!("\n  Output: {}", abs_output);

    if unresolved_hard_fail {
        eprintln!("Error: {} critical unresolved call(s) — conversion artifacts were generated but the run is marked failed. Re-run with --allow-unresolved to accept the degraded semantics.", critical_unresolved_count);
        std::process::exit(1);
    }

    Ok(())
}

/// Issue #149-3: scan generated Java for TOBEFIX markers and `if (false)`
/// unreachable branches; every occurrence becomes a graded list entry
/// (fail-open semantics preserved — they stay compilable, only reported).
fn scan_unreachable_branches(output_dir: &str) -> Vec<fluxgauss::report::SeverityItem> {
    let mut items = Vec::new();
    let java_root = std::path::Path::new(output_dir).join("src/main/java");
    let Ok(entries) = std::fs::read_dir(&java_root) else { return items };
    let mut stack: Vec<std::path::PathBuf> = entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    while let Some(path) = stack.pop() {
        if path.is_dir() {
            if let Ok(sub) = std::fs::read_dir(&path) {
                stack.extend(sub.filter_map(|e| e.ok()).map(|e| e.path()));
            }
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("java") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else { continue };
        let class = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        for (i, line) in content.lines().enumerate() {
            let t = line.trim();
            let is_tobefix = t.contains("/* TOBEFIX") || t.contains("TOBEFIX:");
            let is_if_false = {
                static IF_FALSE: std::sync::LazyLock<regex::Regex> =
                    std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)\bif\s*\(\s*false\s*\)").unwrap());
                IF_FALSE.is_match(t)
            };
            if is_tobefix || is_if_false {
                items.push(fluxgauss::report::SeverityItem {
                    kind: "unreachable_branch".into(),
                    seed: "-".into(),
                    caller: class.clone(),
                    callee: "-".into(),
                    file: path.display().to_string(),
                    line: (i + 1) as u32,
                    note: if is_if_false {
                        "if(false) — 守卫条件含未解析表达式，按 fail-open 置 true".into()
                    } else {
                        "TOBEFIX — 未解析符号 fail-open 降级".into()
                    },
                });
            }
        }
    }
    items
}

/// Issue #153 r3-B: per-seed IT enabled/disabled status. Each
/// `procedure_filter` entry (`pkg.proc[:argc]`) resolves to its generated
/// `*IntegrationTest` method(s) — `test_<javaMethod>_integration` plus the
/// `_N` dedup suffix, matched by prefix — and is classified from the
/// oracle scan (disabled reason / assumeTrue gates → unblock condition).
fn build_itest_seed_status(
    packages: &[fluxgauss::types::PackageInfo],
    filter_entries: &[String],
    oracle: &fluxgauss::test_oracle::TestOracleScan,
) -> Vec<fluxgauss::report::ItestSeedStatus> {
    build_seed_status(packages, filter_entries, oracle, false)
}

/// Issue #153 r4-E: per-seed unit-test oracle status — same seed→proc
/// resolution, matched against `*ServiceTest` methods (`test_<m>_success*`
/// and `test_<m>_errorBranch*`).
fn build_unit_seed_status(
    packages: &[fluxgauss::types::PackageInfo],
    filter_entries: &[String],
    oracle: &fluxgauss::test_oracle::TestOracleScan,
) -> Vec<fluxgauss::report::ItestSeedStatus> {
    build_seed_status(packages, filter_entries, oracle, true)
}

fn build_seed_status(
    packages: &[fluxgauss::types::PackageInfo],
    filter_entries: &[String],
    oracle: &fluxgauss::test_oracle::TestOracleScan,
    unit: bool,
) -> Vec<fluxgauss::report::ItestSeedStatus> {
    let mut out = Vec::new();
    for entry in filter_entries {
        let e = entry.trim();
        if e.is_empty() {
            continue;
        }
        // Strip a trailing `:argc` overload selector.
        let name = match e.rsplit_once(':') {
            Some((n, a)) if !a.is_empty() && a.chars().all(|c| c.is_ascii_digit()) => n,
            _ => e,
        };
        let (pkg_part, proc_part) = match name.rsplit_once('.') {
            Some((p, pr)) => (p, pr),
            None => ("", name),
        };
        let mut methods: Vec<String> = Vec::new();
        let mut enabled = 0usize;
        let mut disabled = 0usize;
        let mut unguarded_methods = 0usize;
        let mut gate_details: Vec<String> = Vec::new();
        // Issue #153 r6-1: per-seed MIGRATED = ≥1 enabled IT method with
        // ≥1 unguarded (non-assumeTrue-gated) assertion — i.e. an
        // executable, non-vacuous oracle. Everything else (no-op /
        // commented CALL / while / dynamic SQL / unresolved stub / no
        // effective assertion) is NOT_MIGRATED with the gate reason.
        let mut has_migrated_assert = false;
        for pkg in packages {
            let pkg_l = pkg.package_name.to_lowercase();
            let pkg_ok = pkg_part.is_empty()
                || pkg_l == pkg_part.to_lowercase()
                || pkg_l.ends_with(&format!(".{}", pkg_part.to_lowercase()));
            if !pkg_ok {
                continue;
            }
            for proc in &pkg.procedures {
                if !proc.proc_name.eq_ignore_ascii_case(proc_part) {
                    continue;
                }
                let java_m = fluxgauss::naming::java_method_name(&proc.proc_name);
                let (class, prefix) = if unit {
                    (
                        format!("{}ServiceTest", fluxgauss::naming::package_to_classname(&pkg.package_name)),
                        format!("test_{}_", java_m),
                    )
                } else {
                    (
                        format!("{}ServiceIntegrationTest", fluxgauss::naming::package_to_classname(&pkg.package_name)),
                        format!("test_{}_integration", java_m),
                    )
                };
                for m in oracle
                    .methods
                    .iter()
                    .filter(|m| m.is_itest != unit && m.class_name == class && m.method.starts_with(&prefix))
                {
                    methods.push(m.method.clone());
                    if m.disabled_reason.is_some() {
                        disabled += 1;
                    } else {
                        enabled += 1;
                        if m.unguarded_asserts > 0 {
                            unguarded_methods += 1;
                            if !unit {
                                has_migrated_assert = true;
                            }
                        }
                    }
                    if m.disabled_reason.is_some() || m.gating_assumes > 0 || m.gated_asserts > 0 {
                        let reason = m
                            .disabled_reason
                            .clone()
                            .unwrap_or_else(|| format!("{} 处 assumeTrue 门控断言", m.gating_assumes));
                        let unblock =
                            m.disabled_reason.as_deref().map(fluxgauss::test_oracle::unblock_condition).unwrap_or("—");
                        gate_details.push(format!("`{}` → {} → {}", m.method, reason, unblock));
                    }
                }
            }
        }
        methods.sort();
        methods.dedup();
        gate_details.sort();
        gate_details.dedup();
        out.push(fluxgauss::report::ItestSeedStatus {
            seed: entry.clone(),
            proc: proc_part.to_string(),
            methods,
            enabled,
            disabled,
            unguarded_methods,
            status: if unit {
                "—".to_string()
            } else if has_migrated_assert {
                "MIGRATED".to_string()
            } else {
                "NOT_MIGRATED".to_string()
            },
            gate_details,
        });
    }
    out
}

/// Merge codeweb closure files (+ `extra_sources`) into the routine source
/// list. Prints a summary; `on_unresolved: fail` aborts on unresolved calls.
fn apply_dependency_graph(
    config: &config::AppConfig,
    sql_files: &mut Vec<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    let stats = fluxgauss::depgraph::resolve_dependency_files(config)?;

    let extra = config.dependency_graph.as_ref().and_then(|d| d.extra_sources.clone()).unwrap_or_default();
    let extra_files = fluxgauss::config::expand_source_patterns(&extra);

    let mut seen: std::collections::HashSet<PathBuf> = sql_files.iter().cloned().collect();
    for f in stats.files.iter().cloned().chain(extra_files) {
        if seen.insert(f.clone()) {
            sql_files.push(f);
        }
    }
    println!("  dependency_graph: {} file(s) from {} closure routine(s)", stats.files.len(), stats.closure_routines);
    if !stats.matched_seeds.is_empty() {
        println!("    seeds matched: {}", stats.matched_seeds.join(", "));
    }
    if !stats.unmatched_seeds.is_empty() {
        println!("    ⚠ seeds unmatched: {}", stats.unmatched_seeds.join(", "));
    }
    if !stats.unresolved.is_empty() {
        println!("    ⚠ unresolved calls in closure: {}", stats.unresolved.len());
        if config.dependency_graph.as_ref().map(|d| d.fail_on_unresolved()).unwrap_or(false) {
            return Err(format!(
                "dependency_graph on_unresolved=fail: {} unresolved call(s): {}",
                stats.unresolved.len(),
                stats.unresolved.join(", ")
            )
            .into());
        }
    }
    Ok(())
}

/// Issue #136 batch-4 F7: a declared source that does not exist must fail
/// loudly — silently generating a skeleton project and exiting 0 hides
/// path/config mistakes (relative `sources` used to resolve against the
/// process CWD instead of the yaml directory).
/// Issue #147: whether the dependency_graph section has effective closure
/// seeds (explicit `seeds` or `procedure_filter` defaults).
fn dg_has_seeds(config: &config::AppConfig) -> bool {
    let Some(dg) = &config.dependency_graph else { return false };
    match &dg.seeds {
        Some(seeds) => seeds.iter().any(|s| !s.trim().is_empty()),
        None => config.procedure_filter.as_ref().is_some_and(|f| f.iter().any(|s| !s.trim().is_empty())),
    }
}

fn reject_missing_sources(sql_files: &[PathBuf], allow_empty: bool) -> Result<(), Box<dyn std::error::Error>> {
    let missing: Vec<String> = sql_files.iter().filter(|p| !p.exists()).map(|p| p.display().to_string()).collect();
    if !missing.is_empty() {
        return Err(format!("Source file(s) not found: {}", missing.join(", ")).into());
    }
    if sql_files.is_empty() && !allow_empty {
        return Err("No source files resolved from config/CLI — nothing to convert.".into());
    }
    Ok(())
}

fn format_validate_error(err: &ogsql_parser::ParserError) -> String {
    match err {
        ogsql_parser::ParserError::UnexpectedToken { location, expected, got } => {
            format!("error at line {}, col {}: expected {}, got {}", location.line, location.column, expected, got)
        }
        ogsql_parser::ParserError::UnexpectedEof { expected, location } => {
            format!(
                "error at line {}, col {}: unexpected end of input, expected {}",
                location.line, location.column, expected
            )
        }
        ogsql_parser::ParserError::ReservedKeywordAsIdentifier { keyword, location } => {
            format!(
                "error at line {}, col {}: reserved keyword '{}' cannot be used as identifier",
                location.line, location.column, keyword
            )
        }
        ogsql_parser::ParserError::UnsupportedSyntax { location, syntax, hint } => {
            format!("error at line {}, col {}: {} ({})", location.line, location.column, syntax, hint)
        }
        ogsql_parser::ParserError::Warning { message, .. } => {
            format!("warning: {}", message)
        }
        ogsql_parser::ParserError::TokenizerError(e) => {
            format!("tokenizer error: {}", e)
        }
    }
}

fn resolve_inputs(cli: &Cli) -> Result<(config::AppConfig, Vec<PathBuf>, String), Box<dyn std::error::Error>> {
    if let Some(config_path) = &cli.config {
        if !config_path.exists() {
            return Err(format!("Config file not found: {}", config_path.display()).into());
        }
        let config = config::load_config(config_path)?;
        let output_dir = config.output_dir_or_default();
        let sql_files = config.resolve_source_files();
        // Issue #147: a DG-only config (dependency_graph enabled with
        // effective seeds, no `sources`) is valid — source files come from
        // the codeweb closure applied later in run(). Defer the emptiness
        // rejection; missing-file rejection still applies immediately.
        let dg_only = sql_files.is_empty() && fluxgauss::depgraph::is_enabled(&config) && dg_has_seeds(&config);
        reject_missing_sources(&sql_files, dg_only)?;
        Ok((config, sql_files, output_dir))
    } else if cli.output.is_some() || !cli.sources.is_empty() {
        let output = cli.output.clone().ok_or("Missing --output directory. Use -o <dir> with -s <sql_files>")?;
        let sql_files = fluxgauss::config::expand_source_patterns(
            &cli.sources.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
        );
        reject_missing_sources(&sql_files, false)?;
        let config = config::AppConfig { output_dir: Some(output.to_string_lossy().to_string()), ..Default::default() };
        Ok((config, sql_files, output.to_string_lossy().to_string()))
    } else {
        Err("Missing --config or --output/--sources. Use -c <config.yaml> or -o <dir> -s <sql> [...]".into())
    }
}

/// Issue #156-#159 r5: scan generated `*Service.java` files plus analyzed
/// packages to produce the graded code-fix metrics.
fn scan_code_fix_metrics(
    output_dir: &std::path::Path,
    packages: &[fluxgauss::types::PackageInfo],
    tx_mode: &str,
) -> fluxgauss::report::CodeFixMetrics {
    let mut m = fluxgauss::report::CodeFixMetrics { tx_mode: tx_mode.to_string(), ..Default::default() };
    // Source-side count: bare `RAISE;` rethrows expected.
    // Stub procs emit degraded bodies — their bare RAISEs never reach the
    // service, so they don't count toward the source side of the ratio.
    m.raise_source =
        packages.iter().flat_map(|p| p.procedures.iter()).filter(|p| !p.is_stub()).map(|p| p.bare_raise_count).sum();
    if std::env::var("FLUXGAUSS_DEBUG_RAISE").is_ok() {
        for p in packages {
            for pr in &p.procedures {
                if pr.bare_raise_count > 0 {
                    let has_rethrow = |l: &String| l.contains("BusinessException(__SQLERRM__");
                    let emitted = pr.java_logic_lines.iter().filter(|l| has_rethrow(l)).count()
                        + pr.local_var_defaults.values().filter(|l| has_rethrow(l)).count()
                        + pr.var_assignments.values().filter(|l| has_rethrow(l)).count()
                        + pr.cursor_decls.values().filter(|l| has_rethrow(l)).count();
                    eprintln!(
                        "RAISEDBG\t{}\t{}\tsrc={}\temit_fields={}\tstub={}\tsel={}",
                        p.package_name,
                        pr.name,
                        pr.bare_raise_count,
                        emitted,
                        pr.is_stub(),
                        pr.selection
                    );
                }
            }
        }
    }
    // #158 residual lint on the (post-rewrite) proc bodies.
    m.null_passthrough_remaining =
        packages.iter().map(|p| fluxgauss::generate::service::lint_null_passthrough(p).len()).sum();

    let mut stack = vec![output_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "java")
                && p.file_name().is_some_and(|n| n.to_string_lossy().ends_with("Service.java"))
            {
                let Ok(src) = std::fs::read_to_string(&p) else { continue };
                m.select_into_coerced += src.matches("Object _strResult =").count();
                m.select_into_remaining += src.matches("concatenated string assigned").count();
                m.raise_rethrows += src.matches("throw __e").count()
                    + src.matches("BusinessException(__SQLERRM__").count()
                    + src.matches("BusinessException(__st.__SQLERRM__").count();
                // `_strOrNull(` call sites minus the helper definition.
                m.null_passthrough_rewritten += src.matches("_strOrNull(").count();
                if src.contains("String _strOrNull(Object v)") {
                    m.null_passthrough_rewritten -= 1;
                }
                m.tx_segmented += src.matches("COMMIT → tx segment").count();
                m.tx_unsegmented += src.matches("[TRANSACTION_BOUNDARY: unsegmented]").count();
            }
        }
    }
    m
}
