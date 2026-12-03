use std::path::Path;

use crate::types::{PackageInfo, ProcedureMapping, SkippedItem, UnresolvedCall};

/// Issue #149: one entry of the structured severity list.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SeverityItem {
    /// `unresolved_call` | `silent_stub` | `unreachable_branch` | `it_assertion_missing` | `not_migrated`
    pub kind: String,
    /// procedure_filter seed that pulled the caller in ("-" when no filter)
    pub seed: String,
    pub caller: String,
    pub callee: String,
    pub file: String,
    pub line: u32,
    pub note: String,
}

/// The kinds rendered under the graded severity section (#149).
pub const SEVERITY_KINDS: [&str; 8] = [
    "unresolved_call",
    "silent_stub",
    "unreachable_branch",
    "it_assertion_missing",
    "fixture_schema_drift",
    "dynamic_table_name",
    "not_migrated",
    "sql_function_dependency",
];

#[derive(Debug, Clone)]
pub struct ConversionReport {
    pub timestamp: String,
    pub config_path: String,
    pub output_dir: String,
    pub total_files: usize,
    pub total_packages: usize,
    pub total_procedures: usize,
    pub total_dml: usize,
    pub total_cross_calls: usize,
    pub mappings: Vec<ProcedureMapping>,
    pub skipped: Vec<SkippedItem>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
    pub unresolved_calls: Vec<UnresolvedCall>,
    pub stub_count: usize,
    /// Raw `procedure_filter` entries (#120)
    pub procedure_filter: Vec<String>,
    /// (package, proc_name) pairs excluded by the filter (#120)
    pub excluded_procedures: Vec<(String, String)>,
    /// `procedure_filter` entries that matched no routine (#121)
    pub unmatched_filter: Vec<String>,
    /// Issue #149: structured severity list (graded, each with seed/caller/
    /// callee/file/line)
    pub severity_items: Vec<SeverityItem>,
    /// Issue #153 r3-A: effective-oracle scan of generated unit/IT tests
    /// (set post-`build_report`; None when generation produced no tests).
    pub test_oracle: Option<crate::test_oracle::TestOracleScan>,
    /// Issue #153 r6-3: executed-oracle scan of surefire/failsafe XML
    /// reports from the last Maven run (dual口径 vs the static scan).
    pub executed_oracle: Option<crate::test_oracle::ExecutedOracleScan>,
    /// Issue #153 r3-B: per-seed IT enabled/disabled status rows.
    pub itest_seed_status: Vec<ItestSeedStatus>,
    /// Issue #153 r4-E: per-seed unit-test oracle status rows.
    pub unit_seed_status: Vec<ItestSeedStatus>,
    /// Issue #156-#159 r5: mechanical code-fix metrics (set post-build).
    pub code_fixes: Option<CodeFixMetrics>,
    /// Issue #153 r6-5: residual-marker scan of generated services —
    /// TOBEFIX / fluxgaussUnresolvedFn / commented CALL / procedure not
    /// found, attributed per procedure (caller→callee→reason→source).
    pub unmigrated_scope: Option<crate::unmigrated::UnmigratedScope>,
    /// Issue #153 r7-1: mapper-SQL → DB function dependencies
    /// (deployable → itest-schema.sql/db/functions.sql; else FUNCTION_DEPLOYMENT_GAP).
    pub sql_fn_deps: Vec<crate::sql_fn_dep::SqlFnDependency>,
}

/// Issue #156-#159 r5: report-graded metrics for the four fixes.
#[derive(Debug, Clone, Default)]
pub struct CodeFixMetrics {
    /// #156: SELECT INTO concat→scalar coercion sites emitted; remaining
    /// dead-path `concatenated string` comments (target 0).
    pub select_into_coerced: usize,
    pub select_into_remaining: usize,
    /// #157: source bare `RAISE;` count vs emitted rethrow sites.
    pub raise_source: usize,
    pub raise_rethrows: usize,
    /// #158: `String.valueOf(...)` sites rewritten to `_strOrNull(...)`;
    /// remaining bare mapper/service `String.valueOf` hits (lint).
    pub null_passthrough_rewritten: usize,
    pub null_passthrough_remaining: usize,
    /// #159: COMMIT boundaries honored via TransactionTemplate segments vs
    /// marked `[TRANSACTION_BOUNDARY: unsegmented]`; `single` mode degrades
    /// all boundaries to unsegmented (declared).
    pub tx_segmented: usize,
    pub tx_unsegmented: usize,
    pub tx_mode: String,
}

/// Issue #153 r3-B/r4-E: one `procedure_filter` target's test gate status
/// (shared shape for the IT and unit status tables).
#[derive(Debug, Clone)]
pub struct ItestSeedStatus {
    pub seed: String,
    pub proc: String,
    /// matched generated test method names (empty = none emitted)
    pub methods: Vec<String>,
    pub enabled: usize,
    pub disabled: usize,
    /// enabled methods carrying ≥1 unguarded assertion (unit oracle)
    pub unguarded_methods: usize,
    /// Issue #153 r6-1: "MIGRATED" / "NOT_MIGRATED" for IT seeds (derived
    /// from `proc_noop_or_commented`); "—" for unit rows.
    pub status: String,
    /// "method → reason → unblock" detail rows for gated/disabled methods
    pub gate_details: Vec<String>,
}

impl Default for ConversionReport {
    fn default() -> Self {
        Self::new()
    }
}

impl ConversionReport {
    pub fn new() -> Self {
        Self {
            timestamp: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            config_path: String::new(),
            output_dir: String::new(),
            total_files: 0,
            total_packages: 0,
            total_procedures: 0,
            total_dml: 0,
            total_cross_calls: 0,
            mappings: Vec::new(),
            skipped: Vec::new(),
            warnings: Vec::new(),
            errors: Vec::new(),
            unresolved_calls: Vec::new(),
            stub_count: 0,
            procedure_filter: Vec::new(),
            excluded_procedures: Vec::new(),
            unmatched_filter: Vec::new(),
            severity_items: Vec::new(),
            test_oracle: None,
            executed_oracle: None,
            itest_seed_status: Vec::new(),
            unit_seed_status: Vec::new(),
            code_fixes: None,
            unmigrated_scope: None,
            sql_fn_deps: Vec::new(),
        }
    }

    /// Issue #149: markdown rendering of the graded severity list.
    fn severity_markdown(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.severity_items.is_empty() {
            return lines;
        }
        lines.push("---".into());
        lines.push(String::new());
        lines.push(
            "## ⚠️ 分级清单（#149/#153 r6）— unresolved / silent stub / unreachable / NOT MIGRATED / 断言缺口".into(),
        );
        lines.push(String::new());
        for kind in SEVERITY_KINDS {
            let items: Vec<&SeverityItem> = self.severity_items.iter().filter(|i| i.kind == kind).collect();
            if items.is_empty() {
                continue;
            }
            let title = match kind {
                "unresolved_call" => "### unresolved call（未解析调用）",
                "silent_stub" => "### silent stub（静默降级 stub）",
                "unreachable_branch" => "### unreachable branch（不可达分支 / TOBEFIX / if(false)）",
                "fixture_schema_drift" => {
                    "### FIXTURE_SCHEMA_DRIFT（remote fixture/表结构漂移 — 运行时 assumeTrue 中止，计入 not-asserted）"
                }
                "dynamic_table_name" => "### dynamic_table_name（动态表名/片段 ${} — 绑定可运行 / 未绑定已 stub）",
                "not_migrated" => "### NOT MIGRATED（未迁移 — no-op/注释调用/无业务效果，IT 禁用且无断言）",
                "sql_function_dependency" => {
                    "### SQL FUNCTION DEPENDENCY / FUNCTION_DEPLOYMENT_GAP（mapper SQL 调用 DB 函数 — 部署或 IT 禁用）"
                }
                _ => "### IT ASSERTION MISSING（集成测试缺有效断言）",
            };
            lines.push(title.to_string());
            lines.push(String::new());
            lines.push("| seed | caller | callee | 源文件:行号 | 说明 |".into());
            lines.push("|---|---|---|---|---|".into());
            for it in items {
                lines.push(format!(
                    "| {} | `{}` | `{}` | `{}:{}` | {} |",
                    it.seed, it.caller, it.callee, it.file, it.line, it.note
                ));
            }
            lines.push(String::new());
        }
        lines
    }

    pub fn to_markdown(&self) -> String {
        let mut lines = Vec::new();
        lines.push("# FluxGauss 转换报告".into());
        lines.push(String::new());
        lines.push(format!("**生成时间**: {}  ", self.timestamp));
        lines.push(format!("**配置文件**: {}  ", self.config_path));
        lines.push(format!("**输出目录**: `{}`", self.output_dir));
        lines.push(String::new());
        lines.push("---".into());
        lines.push(String::new());
        lines.push("## 概览".into());
        lines.push(String::new());
        lines.push("| 指标 | 数量 |".into());
        lines.push("|------|------|".into());
        lines.push(format!("| 转换的包 | {} |", self.total_packages));
        lines.push(format!("| 存储过程/函数 | {} |", self.total_procedures));
        lines.push(format!("| 提取的 DML (MyBatis mapper) | {} |", self.total_dml));
        lines.push(format!("| 跨包调用 | {} |", self.total_cross_calls));
        let converted = self.mappings.iter().filter(|m| !m.is_stub).count();
        lines.push(format!("| 成功转换 | {} |", converted));
        if self.stub_count > 0 {
            lines.push(format!("| ⚠️ Stub（需人工审查） | {} |", self.stub_count));
        }
        lines.push(format!("| ⏭ 跳过（不涉及存储过程） | {} |", self.skipped.len()));
        if !self.procedure_filter.is_empty() {
            let n_target = self.mappings.iter().filter(|m| m.selection == "target").count();
            let n_closure = self.mappings.iter().filter(|m| m.selection == "closure").count();
            lines.push(format!("| 🎯 procedure_filter 目标存过 | {} |", n_target));
            lines.push(format!("| 🔗 闭包自动纳入存过 | {} |", n_closure));
            lines.push(format!("| ⏭ 未选中存过（未生成） | {} |", self.excluded_procedures.len()));
        }
        if !self.unresolved_calls.is_empty() {
            lines.push(format!("| ⚠️ 未解析的跨包调用 | {} |", self.unresolved_calls.len()));
        }
        if !self.severity_items.is_empty() {
            for kind in SEVERITY_KINDS {
                let n = self.severity_items.iter().filter(|i| i.kind == kind).count();
                if n > 0 {
                    let label = match kind {
                        "unresolved_call" => "⚠️ 分级: unresolved call",
                        "silent_stub" => "⚠️ 分级: silent stub",
                        "unreachable_branch" => "⚠️ 分级: unreachable branch",
                        "fixture_schema_drift" => "⚠️ 分级: FIXTURE_SCHEMA_DRIFT",
                        "dynamic_table_name" => "⚠️ 分级: dynamic_table_name",
                        "not_migrated" => "⚠️ 分级: NOT MIGRATED",
                        "sql_function_dependency" => "⚠️ 分级: sql_function_dependency / FUNCTION_DEPLOYMENT_GAP",
                        _ => "⚠️ 分级: IT ASSERTION MISSING",
                    };
                    lines.push(format!("| {} | {} |", label, n));
                }
            }
        }
        lines.push(String::new());

        if !self.excluded_procedures.is_empty() {
            lines.push("---".into());
            lines.push(String::new());
            lines.push("## 存过筛选（procedure_filter）".into());
            lines.push(String::new());
            lines.push("以下存过未进入转换闭包，未生成任何 Java 产物：".into());
            lines.push(String::new());
            let mut by_pkg: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
            for (pkg, proc) in &self.excluded_procedures {
                by_pkg.entry(pkg.clone()).or_default().push(proc.clone());
            }
            for (pkg, procs) in by_pkg {
                let mut procs = procs;
                procs.sort();
                lines.push(format!("- `{}` ({}): {}", pkg, procs.len(), procs.join(", ")));
            }
            lines.push(String::new());
            if !self.unmatched_filter.is_empty() {
                lines.push("以下 procedure_filter 条目未匹配到任何存过：".into());
                lines.push(String::new());
                for u in &self.unmatched_filter {
                    lines.push(format!("- `{}`", u));
                }
                lines.push(String::new());
            }
        }

        if !self.mappings.is_empty() {
            lines.push("---".into());
            lines.push(String::new());
            lines.push("## SQL → Java 映射".into());
            lines.push(String::new());
            let has_sel = self.mappings.iter().any(|m| !m.selection.is_empty());
            if has_sel {
                lines.push("| SQL Procedure | Package | 筛选 | Java Service | Java Method | Stub |".into());
                lines.push("|---|---|---|---|---|---|".into());
            } else {
                lines.push("| SQL Procedure | Package | Java Service | Java Method | Stub |".into());
                lines.push("|---|---|---|---|---|".into());
            }
            for m in &self.mappings {
                let sel = match m.selection.as_str() {
                    "target" => "🎯 目标",
                    "closure" => "🔗 闭包",
                    _ => "—",
                };
                if has_sel {
                    lines.push(format!(
                        "| `{}` | `{}` | {} | `{}` | `{}` | {} |",
                        m.sql_procedure,
                        m.sql_package,
                        sel,
                        m.java_service,
                        m.java_method,
                        if m.is_stub { "⚠️ Stub" } else { "✅" }
                    ));
                } else {
                    lines.push(format!(
                        "| `{}` | `{}` | `{}` | `{}` | {} |",
                        m.sql_procedure,
                        m.sql_package,
                        m.java_service,
                        m.java_method,
                        if m.is_stub { "⚠️ Stub" } else { "✅" }
                    ));
                }
            }
            lines.push(String::new());
        }

        if !self.skipped.is_empty() {
            lines.push("---".into());
            lines.push(String::new());
            lines.push("## ⏭ 跳过项 — 不涉及存储过程，仅作参考".into());
            lines.push(String::new());
            for s in &self.skipped {
                lines.push(format!("- [{}] {} ({})", s.item_type, s.name, s.reason));
            }
            lines.push(String::new());
        }

        if !self.unresolved_calls.is_empty() {
            lines.push("---".into());
            lines.push(String::new());
            lines.push("## ⚠️ 未解析的跨包调用".into());
            lines.push(String::new());
            lines.push("| 调用方 | 被调用方 | 文件 | 参数 | 提示 |".into());
            lines.push("|---|---|---|---|---|".into());
            for call in &self.unresolved_calls {
                lines.push(format!(
                    "| `{}` | `{}` | `{}` | `{}` | {} |",
                    call.caller, call.callee, call.caller_file, call.args, call.hint
                ));
            }
            lines.push(String::new());
        }

        lines.extend(self.severity_markdown());
        lines.extend(self.oracle_markdown());
        lines.extend(self.code_fixes_markdown());
        lines.extend(self.unmigrated_markdown());
        lines.extend(self.sql_fn_deps_markdown());

        if !self.warnings.is_empty() {
            lines.push("---".into());
            lines.push(String::new());
            lines.push("## ⚠️ 警告".into());
            lines.push(String::new());
            for warning in &self.warnings {
                lines.push(format!("- {}", warning));
            }
            lines.push(String::new());
        }

        if !self.errors.is_empty() {
            lines.push("---".into());
            lines.push(String::new());
            lines.push("## ❌ 错误".into());
            lines.push(String::new());
            for e in &self.errors {
                lines.push(format!("- {}", e));
            }
        }

        lines.join("\n")
    }

    /// Issue #153 r3-A/B: effective-oracle metrics, skipped distribution,
    /// and per-seed IT gate status.
    fn oracle_markdown(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let Some(oracle) = &self.test_oracle else {
            return lines;
        };
        lines.push("---".into());
        lines.push(String::new());
        lines.push("## 🧪 测试有效性（effective oracle / skipped 分布 / IT 门控，#153 r3）".into());
        lines.push(String::new());
        lines.push("effective oracle = enabled 方法中含 ≥1 条未门控（非 assumeTrue 后件、非 @Disabled）断言的方法数 / 断言数；`verify(..., atLeast(0))` 视为恒真不计。".into());
        lines.push(String::new());
        lines.push("| 类别 | enabled 方法 | 有未门控断言的方法 | 未门控断言 | 门控断言 | 恒真 verify |".into());
        lines.push("|---|---|---|---|---|---|".into());
        for (label, s) in [("unit", &oracle.unit), ("itest", &oracle.itest)] {
            lines.push(format!(
                "| {} | {} | {} ({:.0}%) | {} | {} | {} |",
                label,
                s.enabled_methods,
                s.methods_with_unguarded,
                if s.enabled_methods > 0 {
                    100.0 * s.methods_with_unguarded as f64 / s.enabled_methods as f64
                } else {
                    0.0
                },
                s.unguarded_asserts,
                s.gated_asserts,
                s.vacuous_verifies,
            ));
        }
        lines.push(String::new());

        // Skipped distribution (static, from generated sources).
        let mut buckets: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        let mut gated_methods = 0usize;
        let mut gated_sites = 0usize;
        for m in &oracle.methods {
            if let Some(r) = &m.disabled_reason {
                *buckets.entry(crate::test_oracle::disabled_bucket(r)).or_default() += 1;
            } else if m.is_itest && m.gating_assumes > 0 {
                gated_methods += 1;
                gated_sites += m.gating_assumes;
            }
        }
        lines.push("### skipped 分布（静态口径）".into());
        lines.push(String::new());
        lines.push("| 类别 | 方法数 |".into());
        lines.push("|---|---|".into());
        lines.push(format!(
            "| assumption-abort（assumeTrue 门控方法 / 门控点） | {} / {} |",
            gated_methods, gated_sites
        ));
        for (k, label) in [
            ("disabled_fail_closed", "@Disabled fail-closed（无有效断言/动态SQL/converter stub）"),
            ("disabled_unresolved_stub", "@Disabled unresolved stub 传染"),
            ("disabled_while_loop", "@Disabled while 不可终止"),
            ("not_migrated", "NOT MIGRATED（no-op/注释调用/无业务效果）"),
            ("function_deployment_gap", "@Disabled FUNCTION_DEPLOYMENT_GAP（SQL 函数不可部署）"),
            ("disabled_other", "@Disabled 其他"),
        ] {
            lines.push(format!("| {} | {} |", label, buckets.get(k).copied().unwrap_or(0)));
        }
        lines.push(String::new());

        // Issue #153 r6-3: executed oracle — dual口径 vs the static scan.
        // Reports come from the *previous* mvn run (generation precedes
        // `mvn test`/`verify`), so this reflects the last executed state.
        if let Some(exec) = &self.executed_oracle {
            if exec.report_files > 0 {
                lines.push("### 实际执行口径（surefire/failsafe XML，最近一次 mvn 运行）".into());
                lines.push(String::new());
                lines.push(
                    "| 套件 | 报告文件 | tests | skipped | failures | errors | 有效执行率 | 执行 oracle |".into(),
                );
                lines.push("|---|---|---|---|---|---|---|---|".into());
                for (s, is_itest) in [(&exec.unit, false), (&exec.itest, true)] {
                    if s.report_files == 0 {
                        continue;
                    }
                    let ran = s.tests.saturating_sub(s.skipped);
                    let rate = if s.tests > 0 { 100.0 * ran as f64 / s.tests as f64 } else { 0.0 };
                    let oracle =
                        exec.executed_oracle_rate(is_itest).map(|r| format!("{:.1}%", r)).unwrap_or_else(|| "—".into());
                    lines.push(format!(
                        "| {} | {} | {} | {} | {} | {} | {:.1}% | {} |",
                        s.suite, s.report_files, s.tests, s.skipped, s.failures, s.errors, rate, oracle
                    ));
                }
                lines.push(String::new());
                lines.push("执行 oracle = 实际 run 且未 skip 的方法中含 ≥1 条未门控断言的比例（surefire/failsafe testcase × 静态 oracle join）；静态口径见上表。".into());
                lines.push(String::new());
            }
        }

        // Per-seed IT status (#153 r3-B, r6-1 MIGRATED/NOT_MIGRATED).
        if !self.itest_seed_status.is_empty() {
            lines.push("### 每 seed IT 状态（procedure_filter 目标）".into());
            lines.push(String::new());
            lines.push("| seed | proc | 状态 | IT 方法 | enabled | disabled | 门控明细 |".into());
            lines.push("|---|---|---|---|---|---|---|".into());
            for s in &self.itest_seed_status {
                lines.push(format!(
                    "| `{}` | `{}` | {} | {} | {} | {} | {} |",
                    s.seed,
                    s.proc,
                    s.status,
                    if s.methods.is_empty() { "—".into() } else { s.methods.join(", ") },
                    s.enabled,
                    s.disabled,
                    if s.gate_details.is_empty() { "—".into() } else { s.gate_details.join("<br>") },
                ));
            }
            lines.push(String::new());
        }

        // Per-seed unit oracle status (#153 r4-E).
        if !self.unit_seed_status.is_empty() {
            lines.push("### 每 seed unit oracle 状态（procedure_filter 目标）".into());
            lines.push(String::new());
            lines.push("| seed | proc | unit 方法 | enabled | 未门控断言方法 | disabled | 门控明细 |".into());
            lines.push("|---|---|---|---|---|---|---|".into());
            for s in &self.unit_seed_status {
                lines.push(format!(
                    "| `{}` | `{}` | {} | {} | {} | {} | {} |",
                    s.seed,
                    s.proc,
                    if s.methods.is_empty() { "—".into() } else { s.methods.join(", ") },
                    s.enabled,
                    s.unguarded_methods,
                    s.disabled,
                    if s.gate_details.is_empty() { "—".into() } else { s.gate_details.join("<br>") },
                ));
            }
            lines.push(String::new());
        }

        // 逐条门控清单：disabled 或含门控断言的 itest 方法 → 原因 → 解除条件。
        let gated: Vec<&crate::test_oracle::TestMethodGate> = oracle
            .methods
            .iter()
            .filter(|m| m.is_itest && (m.disabled_reason.is_some() || m.gating_assumes > 0 || m.gated_asserts > 0))
            .collect();
        if !gated.is_empty() {
            lines.push("### IT 门控明细（方法 → 原因 → 解除条件）".into());
            lines.push(String::new());
            lines.push("| 类 | 方法 | 状态 | 原因 | 解除条件 |".into());
            lines.push("|---|---|---|---|---|".into());
            for m in gated {
                let (status, reason) = match &m.disabled_reason {
                    Some(r) => ("@Disabled".to_string(), r.clone()),
                    None if m.gating_assumes > 0 => {
                        ("assumption-gated".to_string(), format!("{} 处 assumeTrue 门控断言", m.gating_assumes))
                    }
                    None => ("enabled".to_string(), format!("{} 处断言在 assumeTrue 之后", m.gated_asserts)),
                };
                let unblock = m.disabled_reason.as_deref().map(crate::test_oracle::unblock_condition).unwrap_or("—");
                lines.push(format!("| `{}` | `{}` | {} | {} | {} |", m.class_name, m.method, status, reason, unblock));
            }
            lines.push(String::new());
        }
        lines
    }

    /// Issue #156-#159 r5: graded metrics for the four code fixes.
    fn code_fixes_markdown(&self) -> Vec<String> {
        let Some(m) = &self.code_fixes else {
            return Vec::new();
        };
        let mut lines = vec![
            "## 🔧 代码修复指标（#156 SELECT INTO / #157 RAISE / #158 NULL 透传 / #159 事务分段）".into(),
            String::new(),
            "| 指标 | 数值 | 目标 |".into(),
            "|---|---|---|".into(),
        ];
        let total_raise = m.raise_source.max(1);
        lines.push(format!(
            "| #156 select_into_coercion（concat→标量显式转换） | {} 处已转换 / {} 处残留 dead-path | 残留 = 0 |",
            m.select_into_coerced, m.select_into_remaining
        ));
        lines.push(format!(
            "| #157 raise_rethrow（bare `RAISE;` 重抛） | {}/{} | 96/96 |",
            m.raise_rethrows, total_raise
        ));
        lines.push(format!(
            "| #158 null_passthrough（`String.valueOf` NULL 保真） | {} 处改写 / {} 处残留 | 残留 = 0 |",
            m.null_passthrough_rewritten, m.null_passthrough_remaining
        ));
        let tx_total = m.tx_segmented + m.tx_unsegmented;
        let tx_pct = m.tx_segmented.checked_mul(100).and_then(|v| v.checked_div(tx_total)).unwrap_or(0);
        lines.push(format!(
            "| #159 transaction_boundary（COMMIT 分段，mode=`{}`） | {}/{} = {}% | ≥80% |",
            m.tx_mode, m.tx_segmented, tx_total, tx_pct
        ));
        if m.tx_mode == "single" {
            lines.push(
                "`. 备注：`transaction_mode=single` — 全部 COMMIT 边界降级为 unsegmented（单事务/方法），已声明。"
                    .into(),
            );
        }
        lines.push(String::new());
        lines
    }

    /// Issue #153 r6-5: 未迁移范围 — residual markers in generated
    /// services, per procedure (caller→callee→reason→source). These are
    /// explicitly NOT migrated-success items.
    fn unmigrated_markdown(&self) -> Vec<String> {
        use crate::unmigrated::{KIND_COMMENTED_CALL, KIND_PROCEDURE_NOT_FOUND, KIND_TOBEFIX, KIND_UNRESOLVED_FN};
        let Some(scope) = &self.unmigrated_scope else {
            return Vec::new();
        };
        if scope.is_empty() {
            return Vec::new();
        }
        let mut lines = vec![
            "## 🚫 未迁移范围（residual markers — 以下均非已迁移成功项）".into(),
            String::new(),
            "生成物 `src/main/java/**Service.java` 中仍含降级标记。按类别计数：".into(),
            String::new(),
            "| 类别 | 计数 | 含义 |".into(),
            "|---|---|---|".into(),
        ];
        fn row(scope: &crate::unmigrated::UnmigratedScope, kind: &str, label: &str, meaning: &str) -> String {
            let n = scope.counts.get(kind).copied().unwrap_or(0);
            format!("| {} | {} | {} |", label, n, meaning)
        }
        lines.push(row(scope, KIND_TOBEFIX, "TOBEFIX", "未解析符号 fail-open 降级（`/* TOBEFIX: … */`）"));
        lines.push(row(
            scope,
            KIND_UNRESOLVED_FN,
            "fluxgaussUnresolvedFn",
            "未解析函数 stub（运行时抛 UnsupportedOperationException）",
        ));
        lines.push(row(
            scope,
            KIND_COMMENTED_CALL,
            "注释 CALL",
            "跨存过调用被注释（`// CALL …`，含 procedure not found / arity 缺口）",
        ));
        lines.push(row(
            scope,
            KIND_PROCEDURE_NOT_FOUND,
            "procedure not found",
            "callee 定义包不在 sources（`// CALL … — procedure not found`）",
        ));
        lines.push(String::new());
        lines.push(
            "逐过程明细（caller → callee → 原因 → 来源）。补充来源建议：codeweb 闭包补齐缺失包 / 手工实现。".into(),
        );
        lines.push(String::new());
        lines.push("| caller（pkg.proc） | callee | 类别 | 生成物位置 | 原因 |".into());
        lines.push("|---|---|---|---|---|".into());
        for it in &scope.items {
            lines.push(format!(
                "| `{}` | `{}` | {} | `{}:{}` | {} |",
                it.proc, it.callee, it.kind, it.file, it.line, it.reason
            ));
        }
        lines.push(String::new());
        lines
    }

    /// Issue #153 r7-1: mapper-SQL → DB function dependency inventory.
    /// Deployable DDL is emitted into itest-functions.sql + db/functions.sql;
    /// FUNCTION_DEPLOYMENT_GAP entries disable the owning IT (fail-closed).
    fn sql_fn_deps_markdown(&self) -> Vec<String> {
        if self.sql_fn_deps.is_empty() {
            return Vec::new();
        }
        let deployed = self.sql_fn_deps.iter().filter(|d| d.deployable).count();
        let gaps = self.sql_fn_deps.len() - deployed;
        let mut lines = vec![
            "## 🗄️ SQL 函数依赖（mapper SQL 调用 DB 函数 — sql_function_dependency）".into(),
            String::new(),
            "mapper SQL 内嵌的 PL/pgSQL 函数调用不会随 Java 产物迁移。可部署 DDL（openGauss 方言）已写入 `src/test/resources/itest-functions.sql`（`@Sql(separator=\"//\")` 加载）与 `db/functions.sql`（目标库部署件，内容一致）；FUNCTION_DEPLOYMENT_GAP 对应 IT 已 `@Disabled`（fail-closed，fresh DB 不再报 function does not exist）。".to_string(),
            String::new(),
            format!("| 依赖条目（函数×caller） | {} | 其中可部署 | {} | FUNCTION_DEPLOYMENT_GAP | {} |", self.sql_fn_deps.len(), deployed, gaps),
            String::new(),
            "| 函数 | caller（pkg.proc） | mapper method | 状态 | 源 DDL | 原因 |".into(),
            "|---|---|---|---|---|---|".into(),
        ];
        for d in &self.sql_fn_deps {
            let status = if d.deployable {
                "deployed → itest-functions.sql + db/functions.sql"
            } else {
                "FUNCTION_DEPLOYMENT_GAP → IT @Disabled"
            };
            lines.push(format!(
                "| `{}` | `{}` | {} | {} | `{}` | {} |",
                d.display, d.caller, d.mapper_methods, status, d.source_file, d.gap_reason
            ));
        }
        lines.push(String::new());
        lines
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let content = self.to_markdown();
        std::fs::write(path, content)
    }

    pub fn save_auto(&self, output_dir: &Path) -> Vec<String> {
        let content = self.to_markdown();
        let mut written = Vec::new();

        let report_dir = output_dir.join(".fluxgauss").join("reports");
        if std::fs::create_dir_all(&report_dir).is_ok() {
            let ts = self.timestamp.replace(" ", "_").replace(":", "").replace("-", "");
            let ts_path = report_dir.join(format!("conversion-report-{}.md", ts));
            if std::fs::write(&ts_path, &content).is_ok() {
                written.push(ts_path.to_string_lossy().into_owned());
            }

            let latest_path = report_dir.join("conversion-report-latest.md");
            let _ = std::fs::write(&latest_path, &content);
        }

        written
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_report(
    packages: &[PackageInfo],
    skipped: Vec<SkippedItem>,
    warnings: Vec<String>,
    unresolved_calls: Vec<UnresolvedCall>,
    stub_count: usize,
    config_path: &str,
    output_dir: &str,
    total_files: usize,
    dropped_packages: &[PackageInfo],
    severity_items: Vec<SeverityItem>,
) -> ConversionReport {
    let total_procedures: usize = packages.iter().map(|p| p.procedures.len()).sum();
    let total_dml: usize = packages.iter().flat_map(|p| p.procedures.iter()).map(|p| p.dml_statements.len()).sum();
    let total_cross_calls: usize =
        packages.iter().flat_map(|p| p.procedures.iter()).map(|p| p.service_calls.len()).sum();

    let mut mappings = Vec::new();
    let mut excluded_procedures = Vec::new();
    for pkg in packages {
        let class_name = crate::naming::package_to_classname(&pkg.package_name);
        for proc in &pkg.procedures {
            mappings.push(ProcedureMapping {
                sql_procedure: proc.proc_name.clone(),
                sql_package: pkg.package_name.clone(),
                java_service: format!("{}Service", class_name),
                java_method: crate::naming::java_method_name(&proc.proc_name),
                is_stub: proc.is_stub(),
                notes: Vec::new(),
                selection: proc.selection.clone(),
            });
        }
    }

    for pkg in packages.iter().chain(dropped_packages.iter()) {
        for proc in &pkg.excluded_procedures {
            excluded_procedures.push((pkg.package_name.clone(), proc.name.clone()));
        }
    }

    ConversionReport {
        timestamp: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        config_path: config_path.to_string(),
        output_dir: output_dir.to_string(),
        total_files,
        total_packages: packages.len(),
        total_procedures,
        total_dml,
        total_cross_calls,
        mappings,
        skipped,
        warnings,
        errors: Vec::new(),
        unresolved_calls,
        stub_count,
        procedure_filter: Vec::new(),
        excluded_procedures,
        unmatched_filter: Vec::new(),
        severity_items,
        test_oracle: None,
        executed_oracle: None,
        code_fixes: None,
        unmigrated_scope: None,
        sql_fn_deps: Vec::new(),
        itest_seed_status: Vec::new(),
        unit_seed_status: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_report_new() {
        let report = ConversionReport::new();
        assert_eq!(report.total_files, 0);
        assert!(report.mappings.is_empty());
    }

    #[test]
    fn test_report_to_markdown() {
        let mut report = ConversionReport::new();
        report.total_files = 5;
        report.total_packages = 2;
        report.total_procedures = 10;
        let md = report.to_markdown();
        assert!(md.contains("10"));
        assert!(!md.contains("## SQL"));
    }

    #[test]
    fn test_report_with_mappings() {
        let mut report = ConversionReport::new();
        report.mappings.push(ProcedureMapping {
            sql_procedure: "create_order".into(),
            sql_package: "pkg_order".into(),
            java_service: "OrderService".into(),
            java_method: "createOrder".into(),
            is_stub: false,
            notes: Vec::new(),
            selection: String::new(),
        });
        let md = report.to_markdown();
        assert!(md.contains("create_order"));
        assert!(md.contains("OrderService"));
    }

    #[test]
    fn test_build_report() {
        use crate::types::ProcedureInfo;
        let pkg = crate::types::PackageInfo {
            package_name: "pkg_test".into(),
            procedures: vec![ProcedureInfo::new("pkg_test.do_thing".into(), "pkg_test".into(), "do_thing".into())],
            table_refs: Default::default(),
            package_vars: Default::default(),
            externally_shared_vars: Default::default(),
            source_file: "test.sql".into(),
            source_files: Vec::new(),
            comments: vec![],
            java_package: "com.example".into(),
            custom_types: Default::default(),
            extra_mapper_methods: Vec::new(),
            excluded_procedures: Vec::new(),
        };
        let report = build_report(&[pkg], vec![], vec![], vec![], 0, "test.yaml", "./dest", 1, &[], vec![]);
        assert_eq!(report.total_packages, 1);
        assert_eq!(report.total_procedures, 1);
        assert_eq!(report.mappings.len(), 1);
    }

    #[test]
    fn test_report_markdown_warns_on_tobefix_unresolved_call() {
        let mut report = ConversionReport::new();
        report.unresolved_calls.push(UnresolvedCall {
            caller: "pkg_a.do_thing".into(),
            callee: "funcGetFrameDate".into(),
            caller_file: "pkg_a.sql".into(),
            args: "no args".into(),
            hint: "TOBEFIX: 函数/名称未解析（定义包不在 sources 或跨包同名冲突），需人工确认".into(),
            caller_line: 0,
        });
        let md = report.to_markdown();
        assert!(md.contains("## ⚠️ 未解析的跨包调用"));
        assert!(md.contains("TOBEFIX"));
        assert!(md.contains("funcGetFrameDate"));
    }

    #[test]
    fn test_report_severity_graded_list_149() {
        let mut report = ConversionReport::new();
        report.severity_items.push(SeverityItem {
            kind: "unresolved_call".into(),
            seed: "pkg_a.do_thing".into(),
            caller: "pkg_a.do_thing".into(),
            callee: "funcGetFrameDate".into(),
            file: "pkg_a.sql".into(),
            line: 42,
            note: "unresolved".into(),
        });
        report.severity_items.push(SeverityItem {
            kind: "silent_stub".into(),
            seed: "-".into(),
            caller: "pkg_b.heavy".into(),
            callee: "-".into(),
            file: "pkg_b.sql".into(),
            line: 7,
            note: "stub".into(),
        });
        report.severity_items.push(SeverityItem {
            kind: "unreachable_branch".into(),
            seed: "-".into(),
            caller: "PkgAService".into(),
            callee: "-".into(),
            file: "PkgAService.java".into(),
            line: 100,
            note: "TOBEFIX".into(),
        });
        report.severity_items.push(SeverityItem {
            kind: "it_assertion_missing".into(),
            seed: "-".into(),
            caller: "pkg_c.quiet".into(),
            callee: "-".into(),
            file: "pkg_c.sql".into(),
            line: 3,
            note: "IT ASSERTION MISSING".into(),
        });
        let md = report.to_markdown();
        assert!(md.contains("## ⚠️ 分级清单（#149/#153 r6）"), "{}", md);
        assert!(md.contains("### unresolved call"));
        assert!(md.contains("### silent stub"));
        assert!(md.contains("### unreachable branch"));
        assert!(md.contains("IT ASSERTION MISSING"));
        assert!(md.contains("pkg_a.sql:42"), "graded list must carry file:line: {}", md);
        assert!(md.contains("| ⚠️ 分级: unresolved call | 1 |"));
        assert!(md.contains("| ⚠️ 分级: silent stub | 1 |"));
        assert!(md.contains("`pkg_a.do_thing`"));
    }
}
