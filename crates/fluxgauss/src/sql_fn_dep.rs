//! Issue #153 r7-1: SQL-level function dependencies in generated mapper SQL.
//!
//! Mapper XML embeds PL/pgSQL function calls verbatim (e.g. `fnc_com_getday(...)`).
//! The target database does not have these functions unless the source DDL is
//! deployed — previously masked by the fail-open IT runtime guard. This module
//! scans every `DmlStatement`'s SQL text, resolves callees against function
//! definitions found in `sources`, and classifies each dependency:
//!
//! - **deployable** — openGauss/PostgreSQL-dialect `CREATE FUNCTION` DDL is
//!   emitted verbatim into `src/test/resources/itest-schema.sql` and the
//!   standalone `db/functions.sql` deployment artifact (identical content).
//! - **FUNCTION_DEPLOYMENT_GAP** — Oracle PL/SQL-dialect DDL, package members
//!   (no standalone DDL), or callees with no definition in `sources`. Owning
//!   ITs are `@Disabled("FUNCTION_DEPLOYMENT_GAP — <fn>")` (fail-closed)
//!   instead of erroring at runtime on a fresh database.

use crate::types::{DmlStatement, PackageInfo, ProcedureInfo};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// One mapper-SQL → DB-function dependency (deduped per function × caller proc).
#[derive(Debug, Clone)]
pub struct SqlFnDependency {
    /// Lowercase bare callable name (e.g. `fnc_com_getday`).
    pub function: String,
    /// Best display name from the definition (`BIGFUND.FNC_COM_GETDAY`),
    /// or the bare name when no definition exists in sources.
    pub display: String,
    /// `PKG.PROC` caller whose mapper SQL embeds the call.
    pub caller: String,
    /// Comma-joined mapper method ids containing the call.
    pub mapper_methods: String,
    /// Source DDL path, or "-" when the callee has no definition in sources.
    pub source_file: String,
    pub deployable: bool,
    /// Why the dependency cannot be deployed (empty when deployable).
    pub gap_reason: String,
}

#[derive(Debug, Default)]
pub struct SqlFnDeps {
    pub deps: Vec<SqlFnDependency>,
    /// Deployable `CREATE FUNCTION` DDL statements (deduped, deterministic order).
    pub deployable_ddls: Vec<String>,
    // Resolution indexes, reused by `proc_sql_fn_gaps` for the per-proc check.
    bare_index: HashMap<String, Vec<usize>>,
    qualified_index: HashMap<String, Vec<usize>>,
    defs: Vec<FnDef>,
}

#[derive(Debug)]
struct FnDef {
    /// Lowercase bare proc name (`fnc_com_getday`).
    bare: String,
    /// Lowercase `package.proc_name` qualified form.
    qualified: String,
    /// Display name for reports (`BIGFUND.FNC_COM_GETDAY`).
    display: String,
    source_file: String,
    /// Raw `CREATE FUNCTION` DDL; empty for package-body members.
    ddl: String,
}

fn call_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(?:([a-z_][a-z0-9_]*)\s*\.\s*)?([a-z_][a-z0-9_]*)\s*\(").unwrap())
}

fn deploy_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bRETURNS\b|\bLANGUAGE\s+[a-z_]+\b|AS\s+\$[a-zA-Z_]*\$").unwrap())
}

fn oracle_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\bVARCHAR2\b|%TYPE\b|%ROWTYPE\b|\bNUMBER\s*\(|\bDBMS_|\bUTL_|\bPRAGMA\b|AUTONOMOUS_TRANSACTION|\bXMLTYPE\b",
        )
        .unwrap()
    })
}

/// Corpus convention for user-defined SQL functions (`fnc_*` / `fns_*`).
/// Calls matching this prefix but absent from `sources` are still reported
/// as FUNCTION_DEPLOYMENT_GAP rather than silently ignored.
fn user_fn_prefix(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("fnc_") || n.starts_with("fns_")
}

/// openGauss/PostgreSQL-deployable `CREATE FUNCTION` DDL: PG-dialect markers
/// present and no Oracle-only constructs that openGauss would reject.
fn is_deployable_ddl(ddl: &str) -> bool {
    let t = ddl.trim();
    !t.is_empty() && deploy_marker_re().is_match(t) && !oracle_marker_re().is_match(t)
}

fn collect_fn_defs(packages: &[PackageInfo], dropped: &[PackageInfo], defs: &mut Vec<FnDef>) {
    for pkg in packages.iter().chain(dropped.iter()) {
        for proc in &pkg.procedures {
            if !proc.is_function {
                continue;
            }
            let bare = proc.proc_name.to_lowercase();
            let qualified = if proc.package.is_empty() {
                bare.clone()
            } else {
                format!("{}.{}", proc.package, proc.proc_name).to_lowercase()
            };
            let display = if proc.name.contains('.') {
                proc.name.clone()
            } else if proc.package.is_empty() {
                proc.proc_name.clone()
            } else {
                format!("{}.{}", proc.package, proc.proc_name)
            };
            defs.push(FnDef {
                bare,
                qualified,
                display,
                source_file: proc.source_file.clone(),
                ddl: proc.sql_text.clone(),
            });
        }
    }
}

/// SQL text fragments that land in the mapper XML for one DML statement.
fn dml_sql_text(dml: &DmlStatement) -> String {
    let mut s = dml.sql_text.clone();
    for f in &dml.optional_filters {
        s.push(' ');
        s.push_str(f);
    }
    for dc in &dml.dynamic_conditions {
        s.push(' ');
        s.push_str(&dc.sql_fragment);
        s.push(' ');
        s.push_str(&dc.condition_expr);
    }
    s
}

/// What a single call-site candidate resolves to.
enum Hit {
    /// Indexes into `defs`.
    Defs(Vec<usize>),
    /// User-prefixed callee with no definition in sources.
    Missing,
    /// Not a tracked user function (builtin / non-prefixed unknown).
    Ignore,
}

fn resolve_call(qualifier: Option<&str>, name: &str, deps: &SqlFnDeps) -> Hit {
    if let Some(q) = qualifier {
        let qkey = format!("{}.{}", q, name).to_lowercase();
        if let Some(ix) = deps.qualified_index.get(&qkey) {
            return Hit::Defs(ix.clone());
        }
        // Qualified call into a user package whose member is not in sources.
        if q.to_lowercase().starts_with("pkg_") {
            return Hit::Missing;
        }
        return Hit::Ignore;
    }
    if let Some(ix) = deps.bare_index.get(&name.to_lowercase()) {
        return Hit::Defs(ix.clone());
    }
    if user_fn_prefix(name) {
        return Hit::Missing;
    }
    Hit::Ignore
}

/// Classify resolved defs → (deployable, gap_reason, display, source_file).
fn classify(defs: &[usize], index: &[FnDef]) -> (bool, String, String, String) {
    let mut deployable: Option<&FnDef> = None;
    let mut saw_pkg_member = false;
    let mut saw_oracle_ddl = false;
    let mut first: Option<&FnDef> = None;
    for &i in defs {
        let d = &index[i];
        if first.is_none() {
            first = Some(d);
        }
        if d.ddl.trim().is_empty() {
            saw_pkg_member = true;
        } else if is_deployable_ddl(&d.ddl) {
            if deployable.is_none() {
                deployable = Some(d);
            }
        } else {
            saw_oracle_ddl = true;
        }
    }
    if let Some(d) = deployable {
        return (true, String::new(), d.display.clone(), d.source_file.clone());
    }
    let f = first.map(|d| d.display.clone()).unwrap_or_default();
    let reason = if saw_pkg_member && !saw_oracle_ddl {
        "package member — 无独立 CREATE FUNCTION DDL（需部署整个 PACKAGE）".to_string()
    } else if saw_oracle_ddl {
        "Oracle PL/SQL 方言 DDL — openGauss 不可直接部署，需人工转换".to_string()
    } else {
        "DDL 不可部署".to_string()
    };
    (false, reason, f, first.map(|d| d.source_file.clone()).unwrap_or_default())
}

/// Scan all analyzed packages' mapper-bound SQL for user function calls and
/// resolve each against function definitions in `sources` (+ dropped packages,
/// whose DDL still exists even when procedure_filter excluded the routine).
pub fn analyze(packages: &[PackageInfo], dropped: &[PackageInfo]) -> SqlFnDeps {
    let mut defs = Vec::new();
    collect_fn_defs(packages, dropped, &mut defs);
    let mut bare_index: HashMap<String, Vec<usize>> = HashMap::new();
    let mut qualified_index: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, d) in defs.iter().enumerate() {
        bare_index.entry(d.bare.clone()).or_default().push(i);
        qualified_index.entry(d.qualified.clone()).or_default().push(i);
    }
    let mut out = SqlFnDeps { bare_index, qualified_index, defs, ..Default::default() };

    // (fn_key, caller) → (display, source_file, deployable, gap_reason, methods)
    type MergedDep = (String, String, bool, String, Vec<String>);
    let mut merged: HashMap<(String, String), MergedDep> = HashMap::new();

    for pkg in packages {
        for proc in &pkg.procedures {
            let caller = format!("{}.{}", pkg.package_name, proc.proc_name);
            for dml in &proc.dml_statements {
                let text = dml_sql_text(dml);
                for caps in call_re().captures_iter(&text) {
                    let qualifier = caps.get(1).map(|m| m.as_str());
                    let name = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                    if name.is_empty() {
                        continue;
                    }
                    let fn_key = name.to_lowercase();
                    match resolve_call(qualifier, name, &out) {
                        Hit::Defs(ix) => {
                            let (deployable, reason, display, src) = classify(&ix, &out.defs);
                            let e = merged
                                .entry((fn_key, caller.clone()))
                                .or_insert_with(|| (display, src, deployable, reason, Vec::new()));
                            if !e.4.contains(&dml.method_id) {
                                e.4.push(dml.method_id.clone());
                            }
                        }
                        Hit::Missing => {
                            let e = merged.entry((fn_key, caller.clone())).or_insert_with(|| {
                                (
                                    name.to_string(),
                                    "-".to_string(),
                                    false,
                                    "callee 定义不在 sources（无源 DDL）".to_string(),
                                    Vec::new(),
                                )
                            });
                            if !e.4.contains(&dml.method_id) {
                                e.4.push(dml.method_id.clone());
                            }
                        }
                        Hit::Ignore => {}
                    }
                }
            }
        }
    }

    let mut deps: Vec<SqlFnDependency> = merged
        .into_iter()
        .map(|((function, caller), (display, source_file, deployable, gap_reason, mut methods))| {
            methods.sort();
            methods.dedup();
            SqlFnDependency {
                function,
                display,
                caller,
                mapper_methods: methods.join(", "),
                source_file,
                deployable,
                gap_reason,
            }
        })
        .collect();
    deps.sort_by(|a, b| a.function.cmp(&b.function).then_with(|| a.caller.cmp(&b.caller)));
    out.deps = deps;

    // Deployable DDLs, deduped by display name in dependency order.
    let mut ddl_seen: HashSet<String> = HashSet::new();
    for dep in &out.deps {
        if !dep.deployable {
            continue;
        }
        if let Some(ix) = out.bare_index.get(&dep.function) {
            for &i in ix {
                let d = &out.defs[i];
                if is_deployable_ddl(&d.ddl) && ddl_seen.insert(d.display.to_lowercase()) {
                    out.deployable_ddls.push(normalize_ddl(&d.ddl));
                }
            }
        }
    }
    out
}

/// Per-proc FUNCTION_DEPLOYMENT_GAP check: returns the sorted display names of
/// non-deployable SQL functions called by this proc's mapper-bound DML.
pub fn proc_sql_fn_gaps(proc: &ProcedureInfo, deps: &SqlFnDeps) -> Vec<String> {
    let mut hits: Vec<String> = Vec::new();
    for dml in &proc.dml_statements {
        let text = dml_sql_text(dml);
        for caps in call_re().captures_iter(&text) {
            let qualifier = caps.get(1).map(|m| m.as_str());
            let name = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            let gap_display = match resolve_call(qualifier, name, deps) {
                Hit::Defs(ix) => {
                    let (deployable, _, display, _) = classify(&ix, &deps.defs);
                    if deployable {
                        None
                    } else {
                        Some(display)
                    }
                }
                Hit::Missing => Some(name.to_string()),
                Hit::Ignore => None,
            };
            if let Some(d) = gap_display {
                if !hits.contains(&d) {
                    hits.push(d);
                }
            }
        }
    }
    hits.sort();
    hits
}

/// Normalize a `CREATE FUNCTION` statement for script embedding: strip a
/// trailing `/` terminator line and guarantee exactly one trailing `;`.
fn normalize_ddl(ddl: &str) -> String {
    let mut s = ddl.trim().to_string();
    // Remove a trailing `/` on its own line (Oracle script terminator).
    if s.ends_with('/') {
        s = s[..s.len() - 1].trim_end().to_string();
    }
    if !s.ends_with(';') {
        s.push(';');
    }
    s
}

/// Render the deployable function block appended to `itest-schema.sql` and
/// written verbatim to `db/functions.sql` (identical CREATE statements).
pub fn deployable_functions_sql(deps: &SqlFnDeps) -> String {
    if deps.deployable_ddls.is_empty() {
        return String::new();
    }
    let mut s = String::from("\n-- ── SQL function dependencies (sql_function_dependency / r7) ──\n");
    for ddl in &deps.deployable_ddls {
        s.push_str(ddl);
        s.push_str("\n\n");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DmlStatement, DmlType, PackageInfo};

    fn pkg(name: &str, procs: Vec<ProcedureInfo>) -> PackageInfo {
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

    fn proc_with_dml(pkg_name: &str, proc_name: &str, sql: &str) -> ProcedureInfo {
        let mut p =
            ProcedureInfo::new(format!("{}.{}", pkg_name, proc_name), pkg_name.to_string(), proc_name.to_string());
        p.dml_statements.push(DmlStatement {
            sql_type: DmlType::Insert,
            method_id: format!("insert_{}", proc_name),
            sql_text: sql.to_string(),
            ..Default::default()
        });
        p
    }

    fn fn_def(pkg_name: &str, fn_name: &str, ddl: &str, src: &str) -> ProcedureInfo {
        let mut p = ProcedureInfo::new(format!("{}.{}", pkg_name, fn_name), pkg_name.to_string(), fn_name.to_string());
        p.is_function = true;
        p.sql_text = ddl.to_string();
        p.source_file = src.to_string();
        p
    }

    const ORACLE_DDL: &str = "CREATE OR REPLACE FUNCTION BIGFUND.FNC_COM_GETDAY (p_i_scdm VARCHAR2, p_i_day VARCHAR2)\n  RETURN VARCHAR2 IS\nBEGIN\n  RETURN pkg_util_rate.fnc_com_getday(p_i_scdm, p_i_day);\nEND ;\n/";
    const PG_DDL: &str = "CREATE OR REPLACE FUNCTION util.fnc_next_seq() RETURNS bigint\nLANGUAGE plpgsql AS $$\nBEGIN\n  RETURN 1;\nEND;\n$$;";

    #[test]
    fn oracle_dialect_fn_is_gap_not_deployed() {
        let func = fn_def("BIGFUND", "FNC_COM_GETDAY", ORACLE_DDL, "/src/fnc_com_getday.sql");
        let caller = proc_with_dml("PKG_CSBS", "prc_x", "INSERT INTO t SELECT fnc_com_getday('001','20240101')");
        let deps = analyze(&[pkg("PKG_CSBS", vec![caller]), pkg("BIGFUND", vec![func])], &[]);
        assert_eq!(deps.deps.len(), 1);
        let d = &deps.deps[0];
        assert_eq!(d.function, "fnc_com_getday");
        assert!(!d.deployable);
        assert!(d.gap_reason.contains("Oracle"), "{}", d.gap_reason);
        assert!(deps.deployable_ddls.is_empty());
        assert!(deployable_functions_sql(&deps).is_empty());
    }

    #[test]
    fn pg_dialect_fn_is_deployed_to_both_artifacts() {
        let func = fn_def("UTIL", "FNC_NEXT_SEQ", PG_DDL, "/src/fnc_next_seq.sql");
        let caller = proc_with_dml("PKG_A", "prc_y", "SELECT fnc_next_seq() FROM dual");
        let deps = analyze(&[pkg("PKG_A", vec![caller]), pkg("UTIL", vec![func])], &[]);
        assert_eq!(deps.deps.len(), 1);
        assert!(deps.deps[0].deployable);
        assert_eq!(deps.deployable_ddls.len(), 1);
        let block = deployable_functions_sql(&deps);
        assert!(block.contains("CREATE OR REPLACE FUNCTION util.fnc_next_seq()"));
        assert!(block.contains("LANGUAGE plpgsql"));
        // normalize_ddl: no trailing '/' survives, statement ends with ';'
        assert!(!deps.deployable_ddls[0].contains("\n/"));
        assert!(deps.deployable_ddls[0].ends_with(";"));
    }

    #[test]
    fn missing_fn_prefixed_callee_is_gap() {
        let caller = proc_with_dml("PKG_B", "prc_z", "SELECT fnc_totally_missing(1) FROM t");
        let deps = analyze(&[pkg("PKG_B", vec![caller])], &[]);
        assert_eq!(deps.deps.len(), 1);
        assert!(!deps.deps[0].deployable);
        assert_eq!(deps.deps[0].source_file, "-");
        assert!(deps.deps[0].gap_reason.contains("不在 sources"));
    }

    #[test]
    fn builtin_and_non_prefixed_calls_are_ignored() {
        let caller = proc_with_dml(
            "PKG_C",
            "prc_w",
            "SELECT to_char(now(),'yyyymmdd'), count(*), sum(x), coalesce(a,b) FROM t WHERE upper(s) = 'A'",
        );
        let deps = analyze(&[pkg("PKG_C", vec![caller])], &[]);
        assert!(deps.deps.is_empty(), "{:?}", deps.deps.iter().map(|d| &d.function).collect::<Vec<_>>());
    }

    #[test]
    fn package_member_fn_is_gap() {
        // Package-body member: is_function but sql_text empty → no standalone DDL.
        let mut pm = ProcedureInfo::new(
            "PKG_UTIL_RATE.fnc_com_getday".to_string(),
            "PKG_UTIL_RATE".to_string(),
            "fnc_com_getday".to_string(),
        );
        pm.is_function = true;
        let caller = proc_with_dml("PKG_D", "prc_v", "SELECT fnc_com_getday('001','20240101') FROM t");
        let deps = analyze(&[pkg("PKG_D", vec![caller]), pkg("PKG_UTIL_RATE", vec![pm])], &[]);
        assert_eq!(deps.deps.len(), 1);
        assert!(!deps.deps[0].deployable);
        assert!(deps.deps[0].gap_reason.contains("package member"), "{}", deps.deps[0].gap_reason);
    }

    #[test]
    fn proc_sql_fn_gaps_reports_only_gap_fns() {
        let func = fn_def("BIGFUND", "FNC_COM_GETDAY", ORACLE_DDL, "/src/f.sql");
        let pg = fn_def("UTIL", "FNC_NEXT_SEQ", PG_DDL, "/src/g.sql");
        let caller = proc_with_dml(
            "PKG_E",
            "prc_u",
            "SELECT fnc_com_getday('001','20240101'), fnc_next_seq(), to_char(now(),'yyyymmdd') FROM t",
        );
        let deps =
            analyze(&[pkg("PKG_E", vec![caller.clone()]), pkg("BIGFUND", vec![func]), pkg("UTIL", vec![pg])], &[]);
        let gaps = proc_sql_fn_gaps(&caller, &deps);
        assert_eq!(gaps, vec!["BIGFUND.FNC_COM_GETDAY".to_string()]);
    }

    #[test]
    fn filter_dropped_package_still_supplies_ddl() {
        let func = fn_def("BIGFUND", "FNC_COM_GETDAY", ORACLE_DDL, "/src/fnc_com_getday.sql");
        let caller = proc_with_dml("PKG_F", "prc_t", "SELECT fnc_com_getday('001','20240101') FROM t");
        // Function lives only in the dropped set — the dep must still resolve
        // (and still be a gap, since the DDL is Oracle dialect).
        let deps = analyze(&[pkg("PKG_F", vec![caller])], &[pkg("BIGFUND", vec![func])]);
        assert_eq!(deps.deps.len(), 1);
        assert!(!deps.deps[0].deployable);
        assert!(deps.deps[0].source_file.ends_with("fnc_com_getday.sql"));
    }
}
