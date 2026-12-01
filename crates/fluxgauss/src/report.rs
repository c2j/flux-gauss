use std::path::Path;

use crate::types::{PackageInfo, ProcedureMapping, SkippedItem, UnresolvedCall};

/// Issue #149: one entry of the structured severity list.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SeverityItem {
    /// `unresolved_call` | `silent_stub` | `unreachable_branch` | `it_assertion_missing`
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
pub const SEVERITY_KINDS: [&str; 5] =
    ["unresolved_call", "silent_stub", "unreachable_branch", "it_assertion_missing", "fixture_schema_drift"];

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
        lines.push("## ⚠️ 分级清单（#149）— unresolved / silent stub / unreachable branch".into());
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
        assert!(md.contains("## ⚠️ 分级清单（#149）"), "{}", md);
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
