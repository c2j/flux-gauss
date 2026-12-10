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
    /// Def indexes whose translated/verbatim DDL is deployable AND whose
    /// in-body user-function calls all resolve to other good defs
    /// (openGauss validates plpgsql bodies at CREATE time — a call to a
    /// GAP function would break the whole deployment script).
    good_defs: HashSet<usize>,
    /// Lowercase package names present in `sources`/`dropped` — qualifiers
    /// for SQL-level package-member references (`pkg_x.member` used as a
    /// value, not a `pkg.fn(` call).
    package_names: HashSet<String>,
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

/// Base deployable SQL for one def (verbatim PG DDL normalized, or the
/// #166 Oracle→openGauss translation). None ⇒ not deployable at all.
fn deploy_base_sql(d: &FnDef, ctx: &FnTranslateCtx) -> Option<String> {
    if is_deployable_ddl(&d.ddl) {
        Some(normalize_ddl(&d.ddl))
    } else {
        translate_oracle_fn_ddl_ctx(&d.ddl, ctx)
    }
}

/// `(dedup_key, sql)` deploy variants for a def given its base SQL — see
/// `deploy_variants` doc on the analyze() caller.
fn deploy_variants(d: &FnDef, base: &str) -> Vec<(String, String)> {
    if is_deployable_ddl(&d.ddl) {
        return vec![(d.display.to_lowercase(), base.to_string())];
    }
    // Bare function name as emitted (`CREATE OR REPLACE FUNCTION <name>(`).
    let name_m = Regex::new(r"(?i)\bFUNCTION\s+([a-z_][\w$]*)\s*\(").unwrap().captures(base);
    let Some(nm) = name_m else { return Vec::new() };
    let bare = nm.get(1).unwrap().as_str().to_string();
    let mut out = vec![(bare.to_lowercase(), base.to_string())];
    if let Some((pkg, _)) = d.qualified.rsplit_once('.') {
        if !pkg.is_empty() {
            // Emit `<pkg>.<bare>` in schema `<pkg>` so qualified call sites
            // (`PKG_UTIL_RATE.fnc_com_getday(...)`) and package-member bodies
            // referencing `pkg.fn(...)` resolve. PG folds unquoted idents.
            let qname = format!("{}.{}", pkg, bare);
            let open_paren = base.find('(').unwrap_or(base.len());
            let mut qsql = String::from("CREATE OR REPLACE FUNCTION ");
            qsql.push_str(&qname);
            qsql.push_str(&base[open_paren..]);
            out.push((qname.clone(), format!("CREATE SCHEMA IF NOT EXISTS {};\n{}", pkg, qsql)));
        }
    }
    out
}

/// User-function call keys inside emitted SQL: qualified `pkg.fn(` →
/// `"pkg.fn"`, bare `fn(` → `"fn"` (lowercased). Only calls that resolve to
/// a known def are returned — builtins and unknown names are ignored here
/// (unknown `fnc_*`/`fns_*` callees are already GAP'd at dep level).
fn user_fn_call_keys(sql: &str, deps: &SqlFnDeps) -> Vec<String> {
    let mut keys = Vec::new();
    for caps in call_re().captures_iter(sql) {
        let q = caps.get(1).map(|m| m.as_str());
        let n = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        if n.is_empty() {
            continue;
        }
        if let Hit::Defs(_) = resolve_call(q, n, deps) {
            let key = match q {
                Some(qq) => format!("{}.{}", qq, n).to_lowercase(),
                None => n.to_lowercase(),
            };
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    keys
}

/// Fixpoint over candidate defs: a def is deployable only when every
/// user-function it calls in-body resolves to another deployable def.
/// openGauss compiles plpgsql bodies at CREATE FUNCTION time, so emitting a
/// function that references a GAP callee would fail the deployment script.
fn compute_good_defs(deps: &mut SqlFnDeps, bases: &[Option<String>]) {
    let n = deps.defs.len();
    let mut good: HashSet<usize> = (0..n).filter(|&i| bases[i].is_some()).collect();
    loop {
        let mut changed = false;
        for (i, base) in bases.iter().enumerate() {
            if !good.contains(&i) {
                continue;
            }
            let Some(base) = base else { continue };
            for key in user_fn_call_keys(base, deps) {
                // Qualified key `q.n` must match a good def's qualified name;
                // bare key `n` matches any good def's bare name (incl. self —
                // recursion is allowed since the function exists post-CREATE).
                let ok = if key.contains('.') {
                    deps.defs.iter().enumerate().any(|(j, d)| good.contains(&j) && d.qualified == key)
                } else {
                    deps.defs.iter().enumerate().any(|(j, d)| good.contains(&j) && d.bare == key)
                };
                if !ok {
                    good.remove(&i);
                    changed = true;
                    break;
                }
            }
        }
        if !changed {
            break;
        }
    }
    deps.good_defs = good;
}

/// Classify resolved defs → (deployable, gap_reason, display, source_file).
/// `ctx` enables the diagnostic translate pass that names the real blocker.
fn classify(
    defs: &[usize],
    index: &[FnDef],
    good: &HashSet<usize>,
    ctx: Option<&FnTranslateCtx>,
) -> (bool, String, String, String) {
    let mut deployable: Option<&FnDef> = None;
    let mut saw_empty_ddl = false;
    let mut saw_ddl = false;
    let mut first: Option<&FnDef> = None;
    for &i in defs {
        let d = &index[i];
        if first.is_none() {
            first = Some(d);
        }
        if good.contains(&i) && deployable.is_none() {
            deployable = Some(d);
        }
        if d.ddl.trim().is_empty() {
            saw_empty_ddl = true;
        } else {
            saw_ddl = true;
        }
    }
    if let Some(d) = deployable {
        return (true, String::new(), d.display.clone(), d.source_file.clone());
    }
    let f = first.map(|d| d.display.clone()).unwrap_or_default();
    let reason = if saw_empty_ddl && !saw_ddl {
        "package member — 无独立 CREATE FUNCTION DDL（需部署整个 PACKAGE）".to_string()
    } else if saw_ddl {
        // Per-entry reason: name the Oracle constructs that blocked the
        // mechanical translation (first def with non-empty DDL).
        let detail = defs
            .iter()
            .map(|&i| &index[i])
            .find(|d| !d.ddl.trim().is_empty())
            .map(|d| oracle_gap_detail(&d.ddl, ctx))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Oracle 专有构造".to_string());
        format!("Oracle PL/SQL 方言 DDL — {detail}，机械转换不可行，需人工迁移")
    } else {
        "DDL 不可部署".to_string()
    };
    (false, reason, f, first.map(|d| d.source_file.clone()).unwrap_or_default())
}

/// Short construct tags explaining why an Oracle function DDL stayed GAP —
/// used for the per-entry `gap_reason` in FUNCTION_DEPLOYMENT_GAP reports.
/// With a translate ctx this runs the real pipeline and reports the actual
/// blocker; without one it falls back to a construct-presence scan.
fn oracle_gap_detail(ddl: &str, ctx: Option<&FnTranslateCtx>) -> String {
    if let Some(c) = ctx {
        // Already-openGauss DDL that failed only the fixpoint gets an honest
        // dependency reason rather than a misleading Oracle-construct tag.
        if ddl.contains("LANGUAGE plpgsql") || ddl.contains("$fn$") || ddl.contains("$$") {
            return "依赖函数不可部署（fixpoint 未闭合）".to_string();
        }
        return match translate_oracle_fn_ddl_diag(ddl, c) {
            Err(tag) => tag,
            Ok(_) => "依赖函数不可部署（fixpoint 未闭合）".to_string(),
        };
    }
    let (masked, _) = crate::generate::mapper::mask_sql_literals(ddl);
    let checks: &[(&str, &str)] = &[
        (r"(?i)\bEXECUTE\s+IMMEDIATE", "EXECUTE IMMEDIATE"),
        (r"(?i)\bDBMS_[A-Z0-9_]*|\bUTL_[A-Z0-9_]*", "DBMS_/UTL_ 调用"),
        (r"(?i)\bXMLTYPE\b|\bSQLERRM\b|\bSQLCODE\b|\bPRAGMA\b|AUTONOMOUS_TRANSACTION", "Oracle 专有类型/指令"),
        (
            r"(?i)\bCURSOR\b|\bFETCH\b|%\s*(?:NOTFOUND|FOUND|ISOPEN|ROWCOUNT)\b|\bGOTO\b|\bRETURN\s+(?:QUERY|NEXT)\b|\bSQL\s*%",
            "CURSOR/GOTO/RETURN QUERY",
        ),
    ];
    let mut tags: Vec<&str> = Vec::new();
    for (pat, label) in checks {
        if Regex::new(pat).unwrap().is_match(&masked) && !tags.contains(label) {
            tags.push(label);
        }
    }
    for caps in call_re().captures_iter(&masked) {
        let n = caps.get(2).map(|m| m.as_str()).unwrap_or("").to_lowercase();
        if n.starts_with("prc_") || n.starts_with("proc_") {
            tags.push("函数体调用存储过程");
            break;
        }
    }
    if tags.is_empty() {
        "Oracle 方言构造".to_string()
    } else {
        tags.join("、")
    }
}

/// Scan all analyzed packages' mapper-bound SQL for user function calls and
/// resolve each against function definitions in `sources` (+ dropped packages,
/// whose DDL still exists even when procedure_filter excluded the routine).
/// `ddl_schema` is the `CREATE TABLE` column-type map used to resolve
/// `%TYPE`/`%ROWTYPE` anchors during Oracle→openGauss translation.
pub fn analyze(packages: &[PackageInfo], dropped: &[PackageInfo], ddl_schema: &FnTableSchema) -> SqlFnDeps {
    let mut defs = Vec::new();
    collect_fn_defs(packages, dropped, &mut defs);
    let mut bare_index: HashMap<String, Vec<usize>> = HashMap::new();
    let mut qualified_index: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, d) in defs.iter().enumerate() {
        bare_index.entry(d.bare.clone()).or_default().push(i);
        qualified_index.entry(d.qualified.clone()).or_default().push(i);
    }
    let mut out = SqlFnDeps { bare_index, qualified_index, defs, ..Default::default() };
    for p in packages.iter().chain(dropped.iter()) {
        out.package_names.insert(p.package_name.to_lowercase());
    }

    // #166: candidate deploy SQL per def, then fixpoint — openGauss compiles
    // plpgsql bodies at CREATE time, so a function is deployable only when
    // every user-function it calls in-body is itself deployable.
    // fn_names/proc_names classify in-body calls: a call resolving to an
    // is_function def is fine; a call to a non-function routine (procedure)
    // can never deploy.
    let mut fn_names: HashSet<String> = HashSet::new();
    let mut proc_names: HashSet<String> = HashSet::new();
    for d in &out.defs {
        fn_names.insert(d.bare.clone());
        fn_names.insert(d.qualified.clone());
    }
    for p in packages.iter().chain(dropped.iter()) {
        for proc in &p.procedures {
            if proc.is_function {
                continue;
            }
            let bare = proc.proc_name.to_lowercase();
            proc_names.insert(bare.clone());
            let pkg = if proc.package.is_empty() { p.package_name.to_lowercase() } else { proc.package.to_lowercase() };
            if !pkg.is_empty() {
                proc_names.insert(format!("{}.{}", pkg, bare));
            }
        }
    }
    let ctx = FnTranslateCtx { ddl_schema, fn_names: &fn_names, proc_names: &proc_names };
    let bases: Vec<Option<String>> = out.defs.iter().map(|d| deploy_base_sql(d, &ctx)).collect();
    compute_good_defs(&mut out, &bases);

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
                            let (deployable, reason, display, src) =
                                classify(&ix, &out.defs, &out.good_defs, Some(&ctx));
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

    // Deployable DDLs in dependency order. Issue #166: Oracle-dialect defs
    // go through the mechanical `translate_oracle_fn_ddl` rewrite; only
    // `good_defs` (fixpoint-closed over in-body user-fn calls) are emitted —
    // a function referencing a GAP callee would fail CREATE on the target.
    let mut ddl_seen: HashSet<String> = HashSet::new();
    for dep in &out.deps {
        if !dep.deployable {
            continue;
        }
        if let Some(ix) = out.bare_index.get(&dep.function) {
            for &i in ix {
                if !out.good_defs.contains(&i) {
                    continue;
                }
                // Bare + schema-qualified variants cover both `f(...)` and
                // `pkg.f(...)` call sites; dedup key keeps them distinct.
                if let Some(base) = &bases[i] {
                    for (key, sql) in deploy_variants(&out.defs[i], base) {
                        if ddl_seen.insert(key) {
                            out.deployable_ddls.push(sql);
                        }
                    }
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
                    let (deployable, _, display, _) = classify(&ix, &deps.defs, &deps.good_defs, None);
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

fn dotted_chain_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b[a-z_][a-z0-9_]*(?:\.[a-z_][a-z0-9_]*)+").unwrap())
}

/// Issue #155 r5: SQL-level package-member references used as *values* —
/// `pkg_x.member` (package constants/variables) have no deployable object
/// on the target DB, so mapper SQL embedding them cannot run
/// deterministically (DETERMINISTIC_SOURCE_SEMANTICS). Scans whole dotted
/// chains (`schema.pkg.member`, `pkg.rec.field`): a chain ending in `(` is
/// a call owned by `proc_sql_fn_gaps`; otherwise every adjacent pair whose
/// left segment is a package (`pkg_*` prefix or a name seen in
/// `sources`/`dropped`) is reported. Table-alias column refs (`t.col`)
/// never match. String literals/comments are masked before scanning.
/// Returns sorted unique `qual.ident` refs (source case preserved).
pub fn proc_sql_external_refs(proc: &ProcedureInfo, deps: &SqlFnDeps) -> Vec<String> {
    let mut hits: Vec<String> = Vec::new();
    for dml in &proc.dml_statements {
        let text = dml_sql_text(dml);
        let (masked, _spans) = crate::generate::mapper::mask_sql_literals(&text);
        for whole in dotted_chain_re().find_iter(&masked) {
            // `a.b.c…(` is a (possibly schema-qualified) call — owned by
            // proc_sql_fn_gaps, not an external value reference.
            if masked[whole.end()..].trim_start().starts_with('(') {
                continue;
            }
            let segs: Vec<&str> = whole.as_str().split('.').collect();
            for w in segs.windows(2) {
                let q_l = w[0].to_lowercase();
                if !(q_l.starts_with("pkg_") || deps.package_names.contains(&q_l)) {
                    continue;
                }
                let disp = format!("{}.{}", w[0], w[1]);
                if !hits.contains(&disp) {
                    hits.push(disp);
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

// ── Issue #166: Oracle PL/SQL → openGauss mechanical function migration ──
//
// GAP bucket (a): standalone `CREATE FUNCTION` DDL and package-body member
// `FUNCTION … RETURN … IS … END` fragments whose bodies use only constructs
// openGauss plpgsql supports are rewritten to
// `CREATE OR REPLACE FUNCTION name(args) RETURNS t LANGUAGE plpgsql AS $fn$ … $fn$;`.
// Schema qualifiers are stripped (functions land in the itest current
// schema so bare `fnc_*()` call sites resolve). Anything touching Oracle-only
// surface (%TYPE/%ROWTYPE, DBMS_/UTL_, cursors, GOTO, EXECUTE IMMEDIATE,
// schema-qualified/custom types, …) returns None and stays FUNCTION_DEPLOYMENT_GAP.

/// Oracle type name → openGauss type. Returns None for types with no safe
/// equivalent (custom/schema-qualified/collection types).
fn oracle_type_to_pg(t: &str) -> Option<String> {
    let t = t.trim();
    if t.is_empty() {
        return None;
    }
    // Precision/scale suffix preserved verbatim for mapped families.
    let (base, suffix) = match t.find('(') {
        Some(i) => (&t[..i], &t[i..]),
        None => (t, ""),
    };
    let b = base.trim().to_ascii_lowercase();
    // Multi-word / qualified / exotic types we cannot prove deployable.
    if b.contains('.')
        || b.contains(' ')
            && !matches!(
                b.as_str(),
                "double precision"
                    | "character varying"
                    | "timestamp with time zone"
                    | "timestamp without time zone"
                    | "time with time zone"
                    | "time without time zone"
            )
    {
        return None;
    }
    let mapped = match b.as_str() {
        "varchar2" | "varchar" | "nvarchar2" | "nvarchar" | "character varying" => format!("varchar{}", suffix),
        "char" | "character" | "nchar" | "bpchar" => format!("varchar{}", suffix),
        "number" | "numeric" | "decimal" | "dec" => format!("numeric{}", suffix),
        "integer" | "int" | "pls_integer" | "binary_integer" | "simple_integer" => "integer".to_string(),
        "bigint" | "binary_bigint" => "bigint".to_string(),
        "smallint" => "smallint".to_string(),
        "real" | "binary_float" | "float" => "double precision".to_string(),
        "double precision" | "binary_double" => "double precision".to_string(),
        "date" => "timestamp".to_string(),
        "timestamp" | "timestamp with time zone" | "timestamp without time zone" | "timestamptz" => b.clone(),
        "time" | "time with time zone" | "time without time zone" | "timetz" => b.clone(),
        "clob" | "nclob" | "long" | "long raw" => "text".to_string(),
        "blob" | "bfile" | "raw" => "bytea".to_string(),
        "boolean" => "boolean".to_string(),
        "text" => "text".to_string(),
        // openGauss plpgsql cannot return these shapes standalone.
        _ => return None,
    };
    Some(mapped)
}

/// Strip `--` line and `/* */` block comments (quote-aware) from a SQL
/// fragment. Used on the parameter list where commented-out params
/// (`--p_x type`) would otherwise fail param translation.
fn strip_sql_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    let mut in_str = false;
    let mut in_line = false;
    let mut in_block = false;
    while let Some(c) = chars.next() {
        if in_line {
            if c == '\n' {
                in_line = false;
                out.push(c);
            }
            continue;
        }
        if in_block {
            if c == '*' && chars.peek() == Some(&'/') {
                chars.next();
                in_block = false;
            }
            continue;
        }
        if in_str {
            out.push(c);
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    out.push(chars.next().unwrap());
                } else {
                    in_str = false;
                }
            }
            continue;
        }
        match c {
            '\'' => {
                in_str = true;
                out.push(c);
            }
            '-' if chars.peek() == Some(&'-') => {
                chars.next();
                in_line = true;
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                in_block = true;
            }
            _ => out.push(c),
        }
    }
    out
}

/// Schema/custom-qualified type in a *declaration* position
/// (`v_nlist DBE_XMLDOM.DOMNODELIST;`). Only applied to the declare section
/// (text before the first `BEGIN`) — qualified column refs like
/// `SELECT t.kind_id` in the executable body must not trip it.
fn qualified_decl_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?im)^[ \t]*[a-z_][\w$]*[ \t]+[a-z_][\w$]*\.[a-z_][\w$]*(?:\s*[,;]|\s*:=|\s*$)").unwrap()
    })
}

/// Split a parameter list on top-level commas (paren/quote aware).
fn split_top_level_commas(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if in_str {
            cur.push(c);
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    cur.push(chars.next().unwrap());
                } else {
                    in_str = false;
                }
            }
            continue;
        }
        match c {
            '\'' => {
                in_str = true;
                cur.push(c);
            }
            '(' => {
                depth += 1;
                cur.push(c);
            }
            ')' => {
                depth -= 1;
                cur.push(c);
            }
            ',' if depth == 0 => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// Find the index just past the `)` matching the `(` at `open_pos`.
fn match_paren(s: &str, open_pos: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut i = open_pos;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if in_str {
            if c == '\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 1;
                } else {
                    in_str = false;
                }
            }
        } else {
            match c {
                '\'' => in_str = true,
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Find top-level (depth-0, outside strings) keyword; returns byte index.
fn find_top_level_keyword(s: &str, kw: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let kwb = kw.as_bytes();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut i = 0;
    while i + kwb.len() <= bytes.len() {
        let c = bytes[i] as char;
        if in_str {
            if c == '\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 1;
                } else {
                    in_str = false;
                }
            }
            i += 1;
            continue;
        }
        match c {
            '\'' => in_str = true,
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth == 0
            && bytes[i..].len() >= kwb.len()
            && bytes[i..i + kwb.len()].eq_ignore_ascii_case(kwb)
            && (i == 0 || !is_ident_byte(bytes[i - 1]))
            && (i + kwb.len() >= bytes.len() || !is_ident_byte(bytes[i + kwb.len()]))
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// Body-level dialect rewrites safe inside openGauss plpgsql.
fn rewrite_body_dialect(body: &str) -> String {
    // Issue #155 r4 非阻塞1：改写只作用于字符串字面量/注释之外的文本——
    // `'SYSDATE'`、`'NVL(a,b)'`、`'FROM DUAL'` 字面量内容必须原样保留
    // （此前 `RETURN 'SYSDATE';` 被误改成 `RETURN 'now()';'`）。
    fn masked_replace(s: &str, re: &Regex, to: &str) -> String {
        let (masked, spans) = crate::generate::mapper::mask_sql_literals(s);
        let replaced = re.replace_all(&masked, to).to_string();
        crate::generate::mapper::restore_sql_literals(&replaced, &spans)
    }
    let mut s = body.to_string();
    // NVL(a,b) → COALESCE(a,b); NVL2/DECODE already rejected upstream.
    s = masked_replace(&s, &Regex::new(r"(?i)\bNVL\s*\(").unwrap(), "COALESCE(");
    s = masked_replace(&s, &Regex::new(r"(?i)\bSYSDATE\b").unwrap(), "now()");
    // `FROM DUAL` has no PG equivalent; `SELECT … INTO v FROM DUAL` lowers to
    // `SELECT … INTO v` which plpgsql accepts.
    s = masked_replace(&s, &Regex::new(r"(?i)\bFROM\s+DUAL\b").unwrap(), "");
    s
}

/// `EXECUTE IMMEDIATE expr [INTO …]` → plpgsql `EXECUTE expr [INTO …]`.
/// Statements carrying Oracle-only clauses (`USING` bind lists, `BULK
/// COLLECT`, `RETURNING`) have no mechanical equivalent and are left
/// untouched so the residual EXECUTE IMMEDIATE check keeps the function
/// in GAP. Operates on the literal/comment-masked text so `;`/keywords
/// inside strings or comments cannot confuse statement boundaries.
fn rewrite_execute_immediate(body: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    static CLAUSE_RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)\bEXECUTE\s+IMMEDIATE\b").unwrap());
    let clause = CLAUSE_RE.get_or_init(|| Regex::new(r"(?i)\b(?:USING|BULK|RETURNING)\b").unwrap());
    let (masked, spans) = crate::generate::mapper::mask_sql_literals(body);
    // Collect keyword spans first — positions stay valid while rebuilding.
    let mut edits: Vec<(usize, usize)> = Vec::new();
    for m in re.find_iter(&masked) {
        // `FOR rec IN EXECUTE IMMEDIATE q` is cursor syntax, not a
        // statement — the word before the keyword is `IN`; leave it.
        let before = masked[..m.start()].trim_end();
        if before.split_whitespace().last().is_some_and(|w| w.eq_ignore_ascii_case("in")) {
            continue;
        }
        // Statement tail runs to the next `;` (masked literals/comments
        // contain none). No `;` → not a plain statement, leave it.
        let Some(semi) = masked[m.end()..].find(';').map(|i| m.end() + i) else { continue };
        let tail = &masked[m.end()..semi];
        if clause.is_match(tail) {
            continue;
        }
        edits.push((m.start(), m.end()));
    }
    if edits.is_empty() {
        return body.to_string();
    }
    let mut out = String::with_capacity(masked.len());
    let mut last = 0usize;
    for (s, e) in edits {
        out.push_str(&masked[last..s]);
        out.push_str("EXECUTE");
        last = e;
    }
    out.push_str(&masked[last..]);
    crate::generate::mapper::restore_sql_literals(&out, &spans)
}

/// Rewrite Oracle type keywords in PL/pgSQL *declaration* lines
/// (`v_days NUMBER(6);`, `v_name VARCHAR2(8) := …`). Only lines whose first
/// two tokens are `ident TYPE` are touched, so DML/SQL text is unaffected.
/// Returns None when a declaration uses a type with no openGauss equivalent
/// (custom/qualified/collection types) — the whole function stays GAP.
/// plpgsql reserved words that cannot be used as bare variable names
/// (Oracle allows them; e.g. `RESULT varchar(100)` fails CREATE FUNCTION).
fn reserved_decl_ident(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "result" | "found" | "strict")
}

fn fix_declaration_types(body: &str) -> Option<String> {
    static DECL_RE: OnceLock<Regex> = OnceLock::new();
    let re = DECL_RE.get_or_init(|| {
        Regex::new(
            r"(?im)^([ \t]*[a-z_][\w$]*[ \t]+)((?:VARCHAR2|NVARCHAR2|NUMBER|NUMERIC|DECIMAL|CHAR|CHARACTER|NCHAR|VARCHAR|CLOB|NCLOB|LONG|BLOB|BFILE|RAW|DATE|TIMESTAMP|TIME|INTEGER|INT|BIGINT|SMALLINT|PLS_INTEGER|BINARY_INTEGER|BINARY_FLOAT|BINARY_DOUBLE|FLOAT|REAL|BOOLEAN|TEXT)(?:\s*\([^)\n]*\))?)",
        )
        .unwrap()
    });
    let mut out = String::with_capacity(body.len());
    let mut last = 0usize;
    for m in re.find_iter(body) {
        // Group 2 = type token (with optional precision). Re-find on the
        // match text to keep indices simple.
        let mt = m.as_str();
        let cap = re.captures(mt).unwrap();
        let g1 = cap.get(1).unwrap().as_str();
        let ident = g1.trim();
        if reserved_decl_ident(ident) {
            return None;
        }
        let ty = cap.get(2).unwrap().as_str();
        let pg = oracle_type_to_pg(ty)?;
        out.push_str(&body[last..m.start()]);
        out.push_str(g1);
        out.push_str(&pg);
        last = m.end();
    }
    out.push_str(&body[last..]);
    Some(out)
}

/// Position of the first line-anchored `BEGIN` keyword (the executable
/// section opener). Comment text like `-- … begin` mid-line does not match.
fn first_begin_pos(body: &str) -> Option<usize> {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?im)^[ \t]*BEGIN\b").unwrap()).find(body).map(|m| m.start())
}

/// True when the pre-BEGIN section contains declarations (i.e. anything
/// other than comments/whitespace). openGauss plpgsql then needs `DECLARE`.
fn decl_section_has_decls(body: &str) -> bool {
    let end = first_begin_pos(body).unwrap_or(body.len());
    let sec = strip_sql_comments(&body[..end]);
    sec.chars().any(|c| c.is_ascii_alphabetic() || c == '_')
}

/// `ADD_MONTHS(d, n)` → `d + n * interval '1 month'` (openGauss interval
/// arithmetic). Best-effort: only rewrites the outer call shape.
fn rewrite_add_months(body: &str) -> String {
    let re = Regex::new(r"(?i)\bADD_MONTHS\s*\(").unwrap();
    let mut s = body.to_string();
    while let Some(m) = re.find(&s) {
        let open = m.end() - 1;
        let Some(close) = match_paren(&s, open) else { break };
        let args = split_top_level_commas(&s[open + 1..close]);
        if args.len() != 2 {
            break;
        }
        s.replace_range(m.start()..=close, &format!("({} + {} * interval '1 month')", args[0], args[1]));
    }
    s
}

// ── #166 Phases 1–2: bucketed Oracle→openGauss dialect rewrites ──

/// Column-type schema harvested from `CREATE TABLE` DDL in `sources`
/// (`generate::itest::parse_table_ddl`): table_lower → column_lower → type.
pub type FnTableSchema = HashMap<String, HashMap<String, String>>;

/// Shared context for the Oracle→openGauss function translation.
pub struct FnTranslateCtx<'a> {
    /// `%TYPE` anchor resolution source.
    pub ddl_schema: &'a FnTableSchema,
    /// Lowercase bare + `pkg.name` of every `is_function` def — a call
    /// matching one of these is a function call, never a procedure call.
    pub fn_names: &'a HashSet<String>,
    /// Lowercase bare + `pkg.name` of every non-function routine — calls to
    /// these cannot be deployed (openGauss has no procedure objects).
    pub proc_names: &'a HashSet<String>,
}

/// Per-construct labels for the hard-GAP surface — used to name the actual
/// blocker in FUNCTION_DEPLOYMENT_GAP reasons.
fn hard_gap_tag(masked: &str) -> Option<&'static str> {
    const CHECKS: &[(&str, &str)] = &[
        (r"(?i)\bDBMS_[A-Z0-9_]*", "DBMS_ 调用"),
        (r"(?i)\bUTL_[A-Z0-9_]*", "UTL_ 调用"),
        (r"(?i)\bPRAGMA\b|AUTONOMOUS_TRANSACTION", "PRAGMA/AUTONOMOUS_TRANSACTION"),
        (r"(?i)\bXMLTYPE\b", "XMLTYPE"),
        (r"(?i)\bSQLERRM\b|\bSQLCODE\b", "SQLERRM/SQLCODE"),
    ];
    for (pat, label) in CHECKS {
        if Regex::new(pat).unwrap().is_match(masked) {
            return Some(label);
        }
    }
    None
}

/// Per-construct labels for Oracle surface left AFTER the mechanical
/// rewrites — presence forces GAP. Checked against the masked body so
/// literals/comments never false-positive.
fn residual_gap_tag(masked: &str) -> Option<&'static str> {
    const CHECKS: &[(&str, &str)] = &[
        (r"(?i)\bEXECUTE\s+IMMEDIATE\b", "EXECUTE IMMEDIATE（不可翻译形态）"),
        (r"(?i)\bNVL2\s*\(", "NVL2（重写失败）"),
        (r"(?i)\bROWNUM\b", "ROWNUM（不可翻译形态）"),
        (r"(?i)%TYPE\b|%ROWTYPE\b", "%TYPE/%ROWTYPE（解析失败）"),
        (r"(?i)\bCONSTANT\b", "CONSTANT（声明位置异常）"),
        (
            r"(?i)\bCURSOR\b|\bFETCH\b|%\s*(?:NOTFOUND|FOUND|ISOPEN|ROWCOUNT)\b|\bOPEN\s+[a-z_]\w*\s*(?:;|FOR\b)|\bCLOSE\s+[a-z_]\w*\s*;",
            "CURSOR/FETCH 显式游标操作",
        ),
        (r"(?i)\bGOTO\b", "GOTO"),
        (r"(?i)\bRETURN\s+(?:QUERY|NEXT)\b|\bSQL\s*%", "RETURN QUERY/SQL%"),
    ];
    for (pat, label) in CHECKS {
        if Regex::new(pat).unwrap().is_match(masked) {
            return Some(label);
        }
    }
    None
}

/// `NVL2(a,b,c)` → `CASE WHEN a IS NOT NULL THEN b ELSE c END` (B1).
fn rewrite_nvl2_masked(s: &mut String, spans: &[String]) {
    let re = Regex::new(r"(?i)\bNVL2\s*\(").unwrap();
    while let Some(m) = re.find(s) {
        let open = m.end() - 1;
        let Some(close) = match_paren(s, open) else { break };
        let args = split_top_level_commas(&s[open + 1..close]);
        if args.len() != 3 {
            break;
        }
        // openGauss has no nvl2, so the CASE lowering is mandatory — which
        // means arg0's `''` would land directly after `WHEN` and be protected
        // as a literal by `empty_literal_keep`. In B/PG modes that flips the
        // branch (`'' IS NOT NULL` = true), so normalise it to NULL first.
        let arg0 = nullify_empty_literals(&args[0], spans);
        let rep = format!("CASE WHEN {} IS NOT NULL THEN {} ELSE {} END", arg0, args[1], args[2]);
        s.replace_range(m.start()..=close, &rep);
    }
}

/// Oracle `''` ≡ NULL inside an NVL2 argument list. Concatenation operands
/// keep their literal — `x || ''` equals `x` in every compatibility mode,
/// while `x || NULL` is NULL under B/PG (see `empty_literal_keep`).
fn nullify_empty_literals(arg: &str, spans: &[String]) -> String {
    let marker = Regex::new("\x00(\\d+)\x00").unwrap();
    let mut out = String::with_capacity(arg.len());
    let mut last = 0usize;
    for m in marker.find_iter(arg) {
        let Ok(idx) = m.as_str()[1..m.as_str().len() - 1].parse::<usize>() else {
            continue;
        };
        if idx >= spans.len() || spans[idx].trim() != "''" {
            continue;
        }
        // `E''` is PG escape-string syntax, not an Oracle empty literal.
        if arg[..m.start()].chars().last().is_some_and(|c| c == 'e' || c == 'E') {
            continue;
        }
        if is_concat_operand(arg, m.start(), m.end()) {
            continue;
        }
        out.push_str(&arg[last..m.start()]);
        out.push_str("NULL");
        last = m.end();
    }
    out.push_str(&arg[last..]);
    out
}

/// B1: NVL2 → CASE, on masked text so literals/comments are safe.
/// (DECODE is deliberately NOT rewritten — see issue #190.)
fn rewrite_case_fns(body: &str) -> String {
    let (masked, spans) = crate::generate::mapper::mask_sql_literals(body);
    let mut s = masked;
    rewrite_nvl2_masked(&mut s, &spans);
    // Issue #190: DECODE is native on openGauss (and NULL-safe there), so it
    // passes through verbatim — same rule as mapper SQL. Rewriting it to CASE
    // is only equivalent under sql_compatibility=A; in B/PG modes the NULL and
    // '' branches swap.
    crate::generate::mapper::restore_sql_literals(&s, &spans)
}

/// Oracle `''` is NULL — rewrite empty-string literals to NULL so
/// `v_x := ''` / `RETURN ''` behave identically on openGauss (B-adjacent
/// dialect fidelity fix). `E''`-style prefixed literals are left alone.
///
/// The rewrite is restricted to positions where the Oracle `'' ≡ NULL`
/// semantics survive verbatim. `''` is KEPT literal in:
/// - `||` concatenation operands — under B/PG compatibility `a || NULL`
///   yields NULL while `a || ''` yields `a`; under A (Oracle) both yield
///   `a`, so keeping the literal is safe in every mode;
/// - comparison operands inside CASE expressions and simple-CASE `WHEN`
///   operands (NULL never matches there);
/// - DECODE argument lists — openGauss DECODE is native and NULL-safe
///   (issue #190), and its `''` search must stay a literal so B/PG modes
///   keep matching empty strings rather than NULL.
fn rewrite_empty_strings(body: &str) -> String {
    let (masked, spans) = crate::generate::mapper::mask_sql_literals(body);
    let marker = Regex::new("\x00(\\d+)\x00").unwrap();
    let mut out = String::with_capacity(masked.len());
    let mut last = 0usize;
    for m in marker.find_iter(&masked) {
        let idx: usize = m.as_str()[1..m.as_str().len() - 1].parse().unwrap_or(usize::MAX);
        let is_empty = idx < spans.len() && spans[idx].trim() == "''";
        // Guard `E''` / `e''` prefixes (escape-string syntax, not Oracle).
        let prev = masked[..m.start()].chars().last();
        let prefixed = prev.is_some_and(|c| c == 'e' || c == 'E');
        if is_empty && !prefixed && !empty_literal_keep(&masked, m.start(), m.end()) {
            out.push_str(&masked[last..m.start()]);
            out.push_str("NULL");
            last = m.end();
        }
    }
    out.push_str(&masked[last..]);
    crate::generate::mapper::restore_sql_literals(&out, &spans)
}

/// True when `pos` (masked text) sits inside a `DECODE(...)` argument list.
///
/// openGauss DECODE is native and its `''` search is meaningful (issue #190),
/// so `rewrite_empty_strings` must not turn that literal into NULL — in B/PG
/// compatibility modes `DECODE(x, '')` and `DECODE(x, NULL)` differ.
fn inside_decode_args(s: &str, pos: usize) -> bool {
    let b = s.as_bytes();
    // `None` = grouping paren, `Some(is_decode)` = call paren. The innermost
    // *call* decides: `DECODE(a, (''), …)` is still a DECODE argument, while
    // `DECODE(a, upper(''), …)` is an argument of `upper` (Oracle `''` → NULL
    // applies there, and B/PG must not see a bare empty string).
    let mut stack: Vec<Option<bool>> = Vec::new();
    let mut i = 0usize;
    while i < pos && i < b.len() {
        match b[i] {
            b'(' => {
                let end = skip_ws_and_masked_comments_back(b, i);
                let mut j = end;
                while j > 0 && is_ident_byte(b[j - 1]) {
                    j -= 1;
                }
                stack.push(if j == end { None } else { Some(s[j..end].eq_ignore_ascii_case("decode")) });
            }
            b')' => {
                stack.pop();
            }
            _ => {}
        }
        i += 1;
    }
    stack.iter().rev().find_map(|entry| *entry).unwrap_or(false)
}

/// Walk backwards over whitespace and masked comments (`\x00<idx>\x00`),
/// returning the index just past the last byte that is neither.
fn skip_ws_and_masked_comments_back(b: &[u8], mut i: usize) -> usize {
    loop {
        while i > 0 && b[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        // Closing `\x00` of a sentinel, then its digits, then the opening `\x00`.
        if i >= 3 && b[i - 1] == 0 {
            let mut k = i - 1;
            while k > 0 && b[k - 1].is_ascii_digit() {
                k -= 1;
            }
            if k < i - 1 && k > 0 && b[k - 1] == 0 {
                i = k - 1;
                continue;
            }
        }
        return i;
    }
}

/// True when the `''` literal at `ms..me` (masked text) must stay literal.
fn empty_literal_keep(s: &str, ms: usize, me: usize) -> bool {
    if is_concat_operand(s, ms, me) {
        return true;
    }
    if inside_decode_args(s, ms) {
        return true;
    }
    let b = s.as_bytes();
    // Previous significant token (whitespace skipped).
    let mut i = ms;
    while i > 0 && b[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    if i >= 2 {
        // `:=` assignment target → safe to rewrite.
        if b[i - 2] == b':' && b[i - 1] == b'=' {
            return false;
        }
        // Two-char comparison operators → CASE compare position?
        if (b[i - 2] == b'<' && b[i - 1] == b'=')
            || (b[i - 2] == b'>' && b[i - 1] == b'=')
            || (b[i - 2] == b'<' && b[i - 1] == b'>')
            || (b[i - 2] == b'!' && b[i - 1] == b'=')
        {
            return inside_case_expr(s, ms);
        }
    }
    if i >= 1 && (b[i - 1] == b'=' || b[i - 1] == b'<' || b[i - 1] == b'>') {
        return inside_case_expr(s, ms);
    }
    // Trailing word `WHEN` → simple-CASE operand position.
    let mut j = i;
    while j > 0 && is_ident_byte(b[j - 1]) {
        j -= 1;
    }
    j < i && s[j..i].eq_ignore_ascii_case("when")
}

/// Whether the masked-text position `pos` sits inside a CASE expression
/// (SQL `CASE … END`, tracked separately from plpgsql `END IF`/`END LOOP`/
/// `END CASE` block terminators).
fn inside_case_expr(s: &str, pos: usize) -> bool {
    let b = s.as_bytes();
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < pos {
        if is_ident_byte(b[i]) && (i == 0 || !is_ident_byte(b[i - 1])) {
            let st = i;
            while i < pos && is_ident_byte(b[i]) {
                i += 1;
            }
            let word = &s[st..i];
            if word.eq_ignore_ascii_case("case") {
                depth += 1;
            } else if word.eq_ignore_ascii_case("end") {
                // Peek the next word: `END IF`/`END LOOP` close plpgsql
                // blocks (no CASE effect); `END CASE` closes a CASE
                // statement (consume its CASE token too); anything else
                // closes a CASE expression.
                let mut k = i;
                while k < pos && b[k].is_ascii_whitespace() {
                    k += 1;
                }
                let ns = k;
                while k < pos && is_ident_byte(b[k]) {
                    k += 1;
                }
                let nxt = &s[ns..k];
                if nxt.eq_ignore_ascii_case("if") || nxt.eq_ignore_ascii_case("loop") {
                    // block end — no CASE effect
                } else {
                    depth = (depth - 1).max(0);
                    if nxt.eq_ignore_ascii_case("case") {
                        i = k; // consume the CASE token of `END CASE`
                    }
                }
            }
            continue;
        }
        i += 1;
    }
    depth > 0
}

/// Whether the `''` literal at `ms..me` (masked text) is an operand of a
/// `||` concatenation — either side, tolerating wrapping parens
/// (`a || ('')`).
fn is_concat_operand(s: &str, ms: usize, me: usize) -> bool {
    let b = s.as_bytes();
    // Scan backwards over whitespace and `(` — `a || ('')` keeps `''`.
    let mut i = ms;
    loop {
        while i > 0 && b[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        if i > 0 && b[i - 1] == b'(' {
            i -= 1;
            continue;
        }
        break;
    }
    if i >= 2 && b[i - 2] == b'|' && b[i - 1] == b'|' {
        return true;
    }
    // Scan forwards over whitespace for a following `||` (`'' || a`).
    let mut j = me;
    while j < b.len() && b[j].is_ascii_whitespace() {
        j += 1;
    }
    j + 1 < b.len() && b[j] == b'|' && b[j + 1] == b'|'
}

/// Graded GAP reason for ROWNUM shapes that cannot be translated
/// faithfully — the `rownum_dynamic` tag lets the conversion report
/// distinguish dynamic/non-literal ROWNUM uses from other blockers.
fn rownum_err(detail: &str) -> String {
    format!("rownum_dynamic — {detail}")
}

/// Non-comparison predicate keywords that may directly follow `ROWNUM`
/// (`BETWEEN 1 AND 5`, `IN (1)`, `LIKE …`, `IS NULL`, …). None of them
/// has a faithful `LIMIT`/`row_number()` form — `row_number() over ()
/// BETWEEN …` is illegal in WHERE — so they fail closed.
fn rownum_noncmp_pred(after: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*(?:BETWEEN|IN|LIKE|ILIKE|REGEXP|SIMILAR|IS)\b").unwrap()).is_match(after)
}

/// Clause keywords that put a bare `ROWNUM` into predicate/table
/// position when they are the nearest governing keyword scanning
/// backwards — a `row_number() over ()` there is illegal SQL.
fn rownum_ctx_word(w: &str) -> Option<bool> {
    // Some(true) = restricted (predicate/table position → GAP),
    // Some(false) = value boundary (SELECT-list/expression → allow),
    // None = not a clause keyword, keep scanning.
    Some(match w {
        "where" | "and" | "or" | "having" | "on" | "not" | "when" | "values" | "set" | "into" | "from" | "join"
        | "update" | "insert" | "delete" | "merge" | "check" | "using" | "for" | "in" => true,
        "select" | "by" | "distinct" | "all" | "return" | "then" | "else" | "case" | "limit" | "offset" | "union"
        | "intersect" | "except" | "group" | "order" => false,
        _ => return None,
    })
}

/// Backward clause-context scan for a bare `ROWNUM` at `pos`: the nearest
/// governing keyword at the same-or-enclosing paren level decides whether
/// the occurrence sits in predicate position (`WHERE x = rownum`,
/// `VALUES (rownum)`, `UPDATE … SET c = rownum`) where `row_number()`
/// would be illegal. `;`/start-of-body means PL/pgSQL expression context
/// (`RETURN rownum`, `v := rownum`) → allowed.
fn rownum_in_restricted_ctx(s: &str, pos: usize) -> bool {
    let b = s.as_bytes();
    let mut i = pos;
    let mut depth = 0i32;
    while i > 0 {
        let c = b[i - 1];
        match c {
            b')' => {
                depth += 1;
                i -= 1;
                continue;
            }
            b'(' => {
                depth -= 1;
                i -= 1;
                continue;
            }
            b';' => return false,
            _ if is_ident_byte(c) && (i == 1 || !is_ident_byte(b[i - 2])) => {
                // b[i-1] is the FIRST byte of an identifier word (scanning
                // backward we reach it last); extend forward to the end.
                if depth <= 0 {
                    let wstart = i - 1;
                    let mut wend = i;
                    while wend < b.len() && is_ident_byte(b[wend]) {
                        wend += 1;
                    }
                    if let Some(restricted) = rownum_ctx_word(&s[wstart..wend].to_lowercase()) {
                        return restricted;
                    }
                }
                i -= 1;
                continue;
            }
            _ => {
                i -= 1;
                continue;
            }
        }
    }
    false
}

/// B2: `ROWNUM` predicates (`AND rownum <= 1`, `WHERE rownum = 1`) become
/// `LIMIT`/`OFFSET` on the enclosing query; bare `ROWNUM` in value
/// position (SELECT list, ORDER BY, PL/pgSQL expressions) becomes
/// `row_number() over ()`. Fails closed (`Err` with a `rownum_dynamic`
/// grade) on every other shape: non-literal comparisons
/// (`rownum <= a`, `rownum <= '1'` — a window function is illegal in
/// WHERE), non-comparison predicate forms (`BETWEEN`/`IN`/`LIKE`/`IS`),
/// bare `ROWNUM` in predicate/table position, OR-ed predicates, `rownum
/// <> n`, and ROWNUM inside UNION branches where LIMIT would bind the
/// wrong query.
fn rewrite_rownum(body: &str) -> Result<String, String> {
    let (masked, spans) = crate::generate::mapper::mask_sql_literals(body);
    let mut s = masked;
    let rownum_re = Regex::new(r"(?i)\bROWNUM\b").unwrap();
    let cmp_re = Regex::new(r"^\s*(<=|>=|<>|!=|=|<|>)\s*(\d+)").unwrap();
    let cmp_op_re = Regex::new(r"^\s*(<=|>=|<>|!=|=|<|>)").unwrap();
    let kw_re = Regex::new(r"(?i)\b(AND|WHERE)[ \t\r\n]*$").unwrap();
    let and_after_re = Regex::new(r"(?i)^[ \t\r\n]*AND\b").unwrap();
    let or_after_re = Regex::new(r"(?i)^[ \t\r\n]*OR\b").unwrap();
    let lock_re = Regex::new(r"(?i)^FOR\s+(?:NO\s+KEY\s+)?(?:UPDATE|SHARE|KEY\s+SHARE)\b").unwrap();
    let setop_re = Regex::new(r"(?i)^(?:UNION|EXCEPT|INTERSECT)\b").unwrap();
    let bail_re = Regex::new(r"(?i)^(?:WHEN|EXCEPTION|END|LOOP|ELSE|ELSIF|RETURN|DECLARE|BEGIN|THEN)\b").unwrap();
    loop {
        let mut found = None;
        for m in rownum_re.find_iter(&s) {
            // Skip `t.rownum` column refs — residual check will GAP them.
            if m.start() > 0 && s.as_bytes()[m.start() - 1] == b'.' {
                continue;
            }
            found = Some((m.start(), m.end()));
            break;
        }
        let Some((rs, re_)) = found else { break };
        let after = &s[re_..];
        // A comparison operator with a non-numeric-literal RHS
        // (`rownum <= a`, `rownum <= '1'`, `rownum <= 1.5`) has no faithful
        // LIMIT/OFFSET form — fail closed instead of emitting an illegal
        // `row_number() over () <= …` in WHERE.
        if cmp_op_re.is_match(after) && cmp_re.captures(after).is_none() {
            return Err(rownum_err("比较右值非常量"));
        }
        let Some(caps) = cmp_re.captures(after) else {
            // Non-comparison predicate forms (`BETWEEN`/`IN`/`LIKE`/`IS`)
            // and bare ROWNUM in predicate/table position have no
            // faithful `row_number()` form → fail closed.
            if rownum_noncmp_pred(after) || rownum_in_restricted_ctx(&s, rs) {
                return Err(rownum_err("非单比较谓词形态"));
            }
            // Bare ROWNUM in value position → window function equivalent.
            s.replace_range(rs..re_, "row_number() over ()");
            continue;
        };
        let op = caps.get(1).unwrap().as_str();
        let num_lit = caps.get(2).unwrap().as_str();
        let pred_end = re_ + caps.get(0).unwrap().end();
        // `1.5`/`1e5`-style literals: cmp_re stops at the integer part —
        // a trailing `.`/ident byte means the real RHS isn't a plain
        // integer → fail closed.
        if s.as_bytes().get(pred_end).is_some_and(|&c| c == b'.' || is_ident_byte(c)) {
            return Err(rownum_err("比较右值非常量"));
        }
        let num: i64 = num_lit.parse().map_err(|_| rownum_err("行号超出整数范围"))?;
        // Predicate must hang off AND/WHERE of the enclosing query.
        let before = &s[..rs];
        let Some(km) = kw_re.find(before) else {
            return Err(rownum_err("谓词未挂接 AND/WHERE"));
        };
        let is_and = km.as_str().trim_end().eq_ignore_ascii_case("and");
        let after_pred = &s[pred_end..];
        let and_after = and_after_re.find(after_pred);
        let or_after = or_after_re.find(after_pred);
        if or_after.is_some() {
            return Err(rownum_err("OR 复合谓词"));
        }
        // Sibling predicates remain in the WHERE clause → the emitted
        // LIMIT approximates but does not equal Oracle's assign-ROWNUM-
        // then-filter order; annotate the semantic difference.
        let annotate_semantics = is_and || and_after.is_some();
        let (rm_start, rm_end) = if is_and {
            (km.start(), pred_end)
        } else if let Some(aa) = and_after {
            // `WHERE rownum .. AND rest` → keep WHERE, drop predicate+AND.
            (rs, pred_end + aa.end())
        } else {
            // `WHERE rownum ..` sole/last condition → drop WHERE too.
            (km.start(), pred_end)
        };
        let (limit, offset) = match op {
            "=" | "<=" => (Some(num), None),
            "<" => (Some(num - 1), None),
            ">" => (None, Some(num)),
            ">=" => (None, Some(num - 1)),
            _ => return Err(rownum_err("不支持的比较操作符")),
        };
        s.replace_range(rm_start..rm_end, "");
        // Insertion point: scan forward for `;`, a depth-0 `)`, or a
        // `FOR UPDATE/SHARE` locking clause — LIMIT/OFFSET binds last in the
        // query. UNION/EXCEPT/INTERSECT would rebind LIMIT to the wrong
        // query → GAP. Statement keywords mean the query never terminated.
        let bytes = s.as_bytes();
        let mut i = rm_start;
        let mut depth = 0i32;
        let mut ins = None;
        while i < s.len() {
            let c = bytes[i] as char;
            match c {
                '(' => {
                    depth += 1;
                    i += 1;
                    continue;
                }
                ')' => {
                    if depth == 0 {
                        ins = Some(i);
                        break;
                    }
                    depth -= 1;
                    i += 1;
                    continue;
                }
                ';' if depth == 0 => {
                    ins = Some(i);
                    break;
                }
                _ => {}
            }
            if depth == 0 && (i == 0 || !is_ident_byte(bytes[i - 1])) {
                let rest = &s[i..];
                if lock_re.is_match(rest) {
                    ins = Some(i);
                    break;
                }
                if setop_re.is_match(rest) || bail_re.is_match(rest) {
                    return Err(rownum_err("谓词归属查询无法确定"));
                }
            }
            i += 1;
        }
        let Some(ip) = ins else {
            return Err(rownum_err("未找到谓词归属查询的结束位置"));
        };
        let mut clause = String::new();
        if let Some(l) = limit {
            clause.push_str(&format!(" LIMIT {}", l.max(0)));
        }
        if let Some(o) = offset {
            if o > 0 {
                clause.push_str(&format!(" OFFSET {}", o));
            }
        }
        if clause.is_empty() {
            return Err(rownum_err("谓词化简后无 LIMIT/OFFSET 可生成"));
        }
        if annotate_semantics {
            // NB: the comment must not contain the ROWNUM keyword — the
            // rewrite loop would re-match it and corrupt the comment.
            clause.push_str(" /* Oracle 先赋行号再过滤，与 LIMIT 语义近似但不等价 */");
        }
        clause.push(' ');
        s.insert_str(ip, &clause);
    }
    Ok(crate::generate::mapper::restore_sql_literals(&s, &spans))
}

/// Words that can never begin a PL/pgSQL *declaration* — guards the
/// decl-anchored rewrites against matching SQL statements (`SELECT
/// constant FROM …`, `result FROM t`, …).
fn is_decl_blocked_ident(ident: &str) -> bool {
    matches!(
        ident.to_ascii_lowercase().as_str(),
        "select"
            | "insert"
            | "update"
            | "delete"
            | "merge"
            | "where"
            | "and"
            | "or"
            | "not"
            | "null"
            | "case"
            | "when"
            | "then"
            | "else"
            | "elsif"
            | "loop"
            | "if"
            | "for"
            | "while"
            | "return"
            | "begin"
            | "end"
            | "into"
            | "values"
            | "set"
            | "from"
            | "declare"
            | "is"
            | "as"
            | "in"
            | "out"
            | "default"
            | "exception"
            | "exit"
            | "continue"
            | "open"
            | "fetch"
            | "close"
            | "raise"
            | "perform"
            | "execute"
            | "cursor"
            | "forall"
            | "union"
            | "intersect"
            | "except"
            | "order"
            | "group"
            | "by"
            | "having"
            | "limit"
            | "offset"
            | "join"
            | "inner"
            | "left"
            | "right"
            | "full"
            | "outer"
            | "cross"
            | "natural"
            | "on"
            | "using"
            | "true"
            | "false"
            | "distinct"
            | "all"
            | "any"
            | "some"
            | "exists"
            | "between"
            | "like"
            | "ilike"
            | "similar"
            | "escape"
            | "isnull"
            | "notnull"
            | "array"
            | "row"
            | "scalar"
            | "ref"
            | "record"
            | "subtype"
            | "constant"
            | "pragma"
            | "autonomous_transaction"
            | "language"
            | "security"
            | "definer"
            | "invoker"
            | "stable"
            | "volatile"
            | "immutable"
            | "strict"
            | "result"
            | "found"
            | "call"
            | "do"
            | "copy"
            | "with"
            | "recursive"
            | "lateral"
            | "tablesample"
            | "only"
            | "window"
            | "partition"
            | "over"
            | "filter"
            | "within"
            | "range"
            | "rows"
            | "unbounded"
            | "preceding"
            | "following"
            | "current"
            | "exclude"
            | "ties"
            | "others"
            | "first"
            | "last"
            | "respect"
            | "nulls"
            | "asc"
            | "desc"
            | "nulls_first"
            | "nulls_last"
            | "next"
            | "percent"
            | "top"
            | "with_ties"
            | "nowait"
            | "skip"
            | "locked"
            | "share"
            | "key"
            | "of"
            | "no"
            | "wait"
    )
}

/// B3: `name CONSTANT type [:= v]` → `name type [:= v]` — openGauss plpgsql
/// has no CONSTANT modifier; the initializer already supplies the value.
fn rewrite_constant(body: &str) -> String {
    let (masked, spans) = crate::generate::mapper::mask_sql_literals(body);
    static DECL_RE: OnceLock<Regex> = OnceLock::new();
    let re = DECL_RE.get_or_init(|| Regex::new(r"(?im)^([ \t]*[a-z_][\w$]*[ \t]+)CONSTANT\b").unwrap());
    let mut out = String::with_capacity(masked.len());
    let mut last = 0usize;
    for m in re.find_iter(&masked) {
        let caps = re.captures(m.as_str()).unwrap();
        let g1 = caps.get(1).unwrap().as_str();
        let ident = g1.trim();
        if is_decl_blocked_ident(ident) {
            continue;
        }
        // `CONSTANT` must be followed by whitespace then a type token, and
        // the declaration must terminate on the same line.
        let rest = &masked[m.end()..];
        if !rest.starts_with(|c: char| c.is_whitespace()) {
            continue;
        }
        let line_end = rest.find('\n').unwrap_or(rest.len());
        let tail = rest[..line_end].trim_start();
        if !(tail.contains(';') || tail.contains(":=")) {
            continue;
        }
        out.push_str(&masked[last..m.start()]);
        out.push_str(g1);
        last = m.end();
    }
    out.push_str(&masked[last..]);
    crate::generate::mapper::restore_sql_literals(&out, &spans)
}

/// B5: `CURSOR name IS <query>;` decls are inlined into `FOR rec IN <query>
/// LOOP`. Explicit `OPEN`/`FETCH`/`CLOSE` cursor ops are left for the
/// residual check to GAP (no mechanical equivalent).
fn rewrite_cursor_for(body: &str) -> String {
    let (masked, spans) = crate::generate::mapper::mask_sql_literals(body);
    let mut s = masked;
    static CURSOR_RE: OnceLock<Regex> = OnceLock::new();
    let cur_re = CURSOR_RE.get_or_init(|| Regex::new(r"(?i)\bCURSOR\s+([a-z_][\w$]*)\s+IS\b").unwrap());
    let mut decls: Vec<(usize, usize, String, String)> = Vec::new();
    for caps in cur_re.captures_iter(&s) {
        let whole = caps.get(0).unwrap();
        let name = caps.get(1).unwrap().as_str().to_lowercase();
        let qstart = whole.end();
        // Query runs to the first depth-0 `;` (literals/comments are masked).
        let bytes = s.as_bytes();
        let mut depth = 0i32;
        let mut i = qstart;
        let mut semi = None;
        while i < s.len() {
            match bytes[i] as char {
                '(' => depth += 1,
                ')' => depth -= 1,
                ';' if depth == 0 => {
                    semi = Some(i);
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        let Some(semi) = semi else { continue };
        let query = s[qstart..semi].trim().to_string();
        decls.push((whole.start(), semi + 1, name, query));
    }
    for (a, b, _, _) in decls.iter().rev() {
        s.replace_range(*a..*b, "");
    }
    for (_, _, name, query) in &decls {
        let re =
            Regex::new(&format!(r"(?i)(\bFOR\s+[a-z_][\w$.]*\s+IN\s+){}(\s+LOOP\b)", regex::escape(name))).unwrap();
        s = re.replace_all(&s, |c: &regex::Captures| format!("{}{}{}", &c[1], query, &c[2])).to_string();
    }
    crate::generate::mapper::restore_sql_literals(&s, &spans)
}

/// `INTERVALTONUM(d1 - d2)` → epoch-day extraction. openGauss `date`/`timestamp`
/// subtraction yields an interval (not an integer day count like stock PG),
/// so the previous bare-unwrap produced `numeric / interval` runtime errors.
fn unwrap_intervaltonum(body: &str) -> String {
    let mut s = body.to_string();
    let re = Regex::new(r"(?i)\bINTERVALTONUM\s*\(").unwrap();
    while let Some(m) = re.find(&s) {
        let open = m.end() - 1;
        let Some(close) = match_paren(&s, open) else { break };
        let inner = &s[open + 1..close];
        s.replace_range(m.start()..=close, &format!("(extract(epoch from (({}))) / 86400)", inner));
    }
    s
}

/// `to_date(now(), fmt)` / `to_date(<timestamp var>, fmt)` — openGauss
/// `to_date(text,text)` rejects timestamptz/timestamp args at runtime.
/// Rewrite to `to_date(to_char(arg, fmt), fmt)`. Only applied when arg0 is
/// provably temporal (clock function or a var declared `timestamp`/`date`);
/// varchar args are left untouched (to_char(text,…) does not exist).
fn rewrite_todate_now(body: &str, ts_vars: &HashSet<String>) -> String {
    // Collect timestamp/date-declared var names from the body itself.
    static TS_DECL_RE: OnceLock<Regex> = OnceLock::new();
    let decl_re =
        TS_DECL_RE.get_or_init(|| Regex::new(r"(?im)^[ \t]*([a-z_][\w$]*)[ \t]+(?:timestamp\b|date\b)").unwrap());
    let mut vars: HashSet<String> = ts_vars.iter().cloned().collect();
    for caps in decl_re.captures_iter(body) {
        vars.insert(caps.get(1).unwrap().as_str().to_lowercase());
    }
    let ts_fn = Regex::new(
        r"(?i)^(?:now|current_timestamp|systimestamp|localtimestamp|transaction_timestamp|statement_timestamp|clock_timestamp)\s*(?:\(\s*\))?$",
    )
    .unwrap();
    let (masked, spans) = crate::generate::mapper::mask_sql_literals(body);
    let mut s = masked;
    let re = Regex::new(r"(?i)\bTO_DATE\s*\(").unwrap();
    let mut pos = 0usize;
    while let Some(m) = re.find_at(&s, pos) {
        let open = m.end() - 1;
        let Some(close) = match_paren(&s, open) else { break };
        let args = split_top_level_commas(&s[open + 1..close]);
        let rewritable = args.len() == 2 && {
            let a0 = args[0].trim();
            ts_fn.is_match(a0) || vars.contains(&a0.to_lowercase())
        };
        let (ms, me_) = (m.start(), m.end());
        if rewritable {
            let rep = format!("to_date(to_char({}, {}), {})", args[0].trim(), args[1].trim(), args[1].trim());
            s.replace_range(ms..=close, &rep);
            pos = ms + rep.len();
        } else {
            pos = me_;
        }
    }
    crate::generate::mapper::restore_sql_literals(&s, &spans)
}

/// A SQL statement region inside the function body (masked text
/// coordinates) — used to tell variable references apart from same-named
/// table columns when renaming plpgsql-reserved identifiers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SqlRegionKind {
    Select,
    Insert,
    Update,
    Delete,
    Merge,
}

struct SqlRegion {
    start: usize,
    end: usize,
    /// Lowercased column names of tables referenced by this statement
    /// (resolved through `ddl_schema`).
    cols: HashSet<String>,
    /// Lowercased table names referenced by this statement (whether or
    /// not they resolved through `ddl_schema`) — `t.col` qualifiers.
    tables: HashSet<String>,
    /// True when the statement references at least one table that
    /// `ddl_schema` cannot resolve — bare identifiers may be columns of
    /// the unknown table, so renaming must stay conservative.
    unknown_table: bool,
    /// Lowercased table aliases declared in this statement.
    aliases: HashSet<String>,
    /// SELECT … INTO target spans (absolute positions) — always variables.
    into_spans: Vec<(usize, usize)>,
    /// INSERT … VALUES row-expression spans — always variable/expr context.
    values_spans: Vec<(usize, usize)>,
}

/// Scan masked body text for SQL statement regions (SELECT/INSERT/UPDATE/
/// DELETE/MERGE at any paren depth — subqueries count). Each region ends at
/// the first `;` at its own depth, when the paren depth drops below its
/// start depth, or at a plpgsql boundary keyword (THEN/ELSE/LOOP at same
/// depth outside CASE).
fn find_sql_regions(masked: &str, schema: &FnTableSchema) -> Vec<SqlRegion> {
    let b = masked.as_bytes();
    let mut regions = Vec::new();
    let mut i = 0usize;
    let mut depth = 0i32;
    while i < b.len() {
        match b[i] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ if is_ident_byte(b[i]) && (i == 0 || !is_ident_byte(b[i - 1])) => {
                let st = i;
                while i < b.len() && is_ident_byte(b[i]) {
                    i += 1;
                }
                let kind = match masked[st..i].to_ascii_lowercase().as_str() {
                    "select" => Some(SqlRegionKind::Select),
                    "insert" => Some(SqlRegionKind::Insert),
                    "update" => Some(SqlRegionKind::Update),
                    "delete" => Some(SqlRegionKind::Delete),
                    "merge" => Some(SqlRegionKind::Merge),
                    _ => None,
                };
                if let Some(kind) = kind {
                    let end = sql_region_end(masked, i, depth);
                    regions.push(analyze_sql_region(masked, st, end, depth, kind, schema));
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    regions
}

/// End (exclusive) of a SQL region starting after its leading keyword:
/// first `;` at the start depth, depth drop below start depth, or a
/// plpgsql boundary keyword (THEN/ELSE/ELSIF/LOOP) at start depth outside
/// CASE expressions.
fn sql_region_end(s: &str, from: usize, d0: i32) -> usize {
    let b = s.as_bytes();
    let mut depth = d0;
    let mut case_depth = 0i32;
    let mut i = from;
    while i < b.len() {
        match b[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth < d0 {
                    return i;
                }
            }
            b';' if depth == d0 => return i,
            _ if is_ident_byte(b[i]) && (i == 0 || !is_ident_byte(b[i - 1])) => {
                let st = i;
                while i < b.len() && is_ident_byte(b[i]) {
                    i += 1;
                }
                if depth == d0 {
                    let lw = s[st..i].to_ascii_lowercase();
                    match lw.as_str() {
                        "case" => case_depth += 1,
                        "end" => {
                            // `END IF`/`END LOOP` are plpgsql block ends,
                            // `END CASE` closes a CASE statement; other ENDs
                            // close CASE expressions.
                            let mut k = i;
                            while k < b.len() && b[k].is_ascii_whitespace() {
                                k += 1;
                            }
                            let ns = k;
                            while k < b.len() && is_ident_byte(b[k]) {
                                k += 1;
                            }
                            let nxt = s[ns..k].to_ascii_lowercase();
                            if !(nxt == "if" || nxt == "loop") {
                                case_depth = (case_depth - 1).max(0);
                                if nxt == "case" {
                                    i = k;
                                    continue;
                                }
                            } else {
                                return i;
                            }
                        }
                        "then" | "else" | "elsif" | "loop" if case_depth == 0 => return i,
                        _ => {}
                    }
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

/// Tables/columns/aliases/INTO/VALUES spans for one region.
fn analyze_sql_region(
    masked: &str,
    start: usize,
    end: usize,
    depth0: i32,
    kind: SqlRegionKind,
    schema: &FnTableSchema,
) -> SqlRegion {
    // Table-name capture only — the alias is scanned manually afterwards
    // because a regex alias group would swallow the next clause keyword
    // (`INTO result FROM t` would eat `FROM` as the "alias" of `result`).
    // `,` covers comma-separated FROM lists (`FROM a, b`). For SELECT
    // regions `INTO` introduces the INTO-target list, not a table, so it
    // is excluded there (INSERT/MERGE keep it for `INTO t`).
    static TABLE_RE: OnceLock<Regex> = OnceLock::new();
    let table_re = TABLE_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:\b(?:FROM|JOIN|UPDATE|INTO)\s+|,\s*)((?:[a-z_][\w$]*\s*\.\s*)*[a-z_][\w$]*)").unwrap()
    });
    static TABLE_RE_SELECT: OnceLock<Regex> = OnceLock::new();
    let table_re_select = TABLE_RE_SELECT.get_or_init(|| {
        Regex::new(r"(?i)(?:\b(?:FROM|JOIN|UPDATE)\s+|,\s*)((?:[a-z_][\w$]*\s*\.\s*)*[a-z_][\w$]*)").unwrap()
    });
    let active_re = if kind == SqlRegionKind::Select { table_re_select } else { table_re };
    static PAREN_ALIAS_RE: OnceLock<Regex> = OnceLock::new();
    let paren_alias_re = PAREN_ALIAS_RE.get_or_init(|| Regex::new(r"(?i)\)\s+(?:AS\s+)?([a-z_][\w$]*)").unwrap());
    let mut cols: HashSet<String> = HashSet::new();
    let mut tables: HashSet<String> = HashSet::new();
    let mut unknown_table = false;
    let mut aliases: HashSet<String> = HashSet::new();
    let text = &masked[start..end];
    let tb = text.as_bytes();
    for caps in active_re.captures_iter(text) {
        let whole = caps.get(0).unwrap();
        let tbl = caps.get(1).unwrap().as_str();
        let last = tbl.rsplit('.').next().unwrap_or(tbl).trim().to_lowercase();
        tables.insert(last.clone());
        match schema.get(&last) {
            Some(cmap) => {
                for c in cmap.keys() {
                    cols.insert(c.to_lowercase());
                }
            }
            // `dual` is a pseudo-table with no user columns — a bare
            // identifier can never be its column, so it does not make
            // the region's column set unknowable.
            None if last == "dual" => {}
            None => unknown_table = true,
        }
        // Optional alias: `[AS] ident` where ident is not a clause keyword.
        let mut j = whole.end();
        while j < tb.len() && tb[j].is_ascii_whitespace() {
            j += 1;
        }
        // Skip a leading `AS` keyword (word-boundary checked).
        if j + 2 <= tb.len()
            && tb[j..j + 2].eq_ignore_ascii_case(b"as")
            && (j + 2 == tb.len() || !is_ident_byte(tb[j + 2]))
        {
            j += 2;
            while j < tb.len() && tb[j].is_ascii_whitespace() {
                j += 1;
            }
        }
        let ws = j;
        while j < tb.len() && is_ident_byte(tb[j]) {
            j += 1;
        }
        if j > ws {
            let cand = text[ws..j].to_lowercase();
            if !is_decl_blocked_ident(&cand) {
                aliases.insert(cand);
            }
        }
    }
    for caps in paren_alias_re.captures_iter(text) {
        let a = caps.get(1).unwrap().as_str();
        if !is_decl_blocked_ident(a) {
            aliases.insert(a.to_lowercase());
        }
    }
    let into_spans =
        if kind == SqlRegionKind::Select { select_into_spans(masked, start, end, depth0) } else { Vec::new() };
    let values_spans =
        if kind == SqlRegionKind::Insert { insert_values_spans(masked, start, end, depth0) } else { Vec::new() };
    SqlRegion { start, end, cols, tables, unknown_table, aliases, into_spans, values_spans }
}

/// Span(s) of `SELECT … INTO <targets>` inside a SELECT region — the
/// target list runs from after INTO to the next clause keyword/`;` at the
/// region's own paren depth.
fn select_into_spans(masked: &str, start: usize, end: usize, d0: i32) -> Vec<(usize, usize)> {
    let b = masked.as_bytes();
    let mut spans = Vec::new();
    let mut depth = d0;
    let mut i = start;
    while i < end {
        match b[i] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ if is_ident_byte(b[i]) && (i == 0 || !is_ident_byte(b[i - 1])) => {
                let st = i;
                while i < end && is_ident_byte(b[i]) {
                    i += 1;
                }
                if depth == d0 && masked[st..i].eq_ignore_ascii_case("into") {
                    // Target list ends at the next clause keyword at this
                    // depth, `;`, or a depth drop below d0.
                    let mut j = i;
                    let mut d2 = d0;
                    let mut e = end;
                    while j < end {
                        match b[j] {
                            b'(' => d2 += 1,
                            b')' => {
                                d2 -= 1;
                                if d2 < d0 {
                                    e = j;
                                    break;
                                }
                            }
                            b';' if d2 == d0 => {
                                e = j;
                                break;
                            }
                            _ if is_ident_byte(b[j]) && (j == 0 || !is_ident_byte(b[j - 1])) => {
                                let ws = j;
                                while j < end && is_ident_byte(b[j]) {
                                    j += 1;
                                }
                                if d2 == d0
                                    && matches!(
                                        masked[ws..j].to_ascii_lowercase().as_str(),
                                        "from"
                                            | "where"
                                            | "group"
                                            | "order"
                                            | "having"
                                            | "limit"
                                            | "offset"
                                            | "union"
                                            | "intersect"
                                            | "except"
                                    )
                                {
                                    e = ws;
                                    break;
                                }
                                continue;
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                    spans.push((i, e));
                    i = e;
                    continue;
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    spans
}

/// Row-expression spans inside `INSERT … VALUES (…)` groups.
fn insert_values_spans(masked: &str, start: usize, end: usize, d0: i32) -> Vec<(usize, usize)> {
    let b = masked.as_bytes();
    let mut spans = Vec::new();
    let mut depth = d0;
    let mut i = start;
    // Locate the VALUES keyword at region depth.
    while i < end {
        match b[i] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ if is_ident_byte(b[i]) && (i == 0 || !is_ident_byte(b[i - 1])) => {
                let st = i;
                while i < end && is_ident_byte(b[i]) {
                    i += 1;
                }
                if depth == d0 && masked[st..i].eq_ignore_ascii_case("values") {
                    let mut j = i;
                    while j < end {
                        while j < end && b[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if j < end && b[j] == b',' {
                            j += 1;
                            continue;
                        }
                        if j < end && b[j] == b'(' {
                            if let Some(close) = match_paren(masked, j) {
                                if close <= end {
                                    spans.push((j + 1, close));
                                    j = close + 1;
                                    continue;
                                }
                            }
                            break;
                        }
                        break;
                    }
                    return spans;
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    spans
}

/// Lowercased word immediately before `pos` (whitespace skipped); "" when
/// the previous token isn't an identifier.
fn prev_word(s: &str, pos: usize) -> String {
    let b = s.as_bytes();
    let mut i = pos;
    while i > 0 && b[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    let mut j = i;
    while j > 0 && is_ident_byte(b[j - 1]) {
        j -= 1;
    }
    s[j..i].to_lowercase()
}

/// Rename plpgsql-reserved decl identifiers (`RESULT`/`FOUND`/`STRICT`)
/// Oracle permits as variable names. Detection is decl-anchored: line starts
/// with the word, next token is not a SQL keyword, and the line ends with
/// `;`/`:=`/`,` on the same line.
///
/// Renaming applies to *variable references* only: declarations, INTO
/// targets, assignment LHS, and PL/pgSQL expression contexts. Inside SQL
/// statements a bare identifier that resolves to a column of a table in
/// that statement's scope (or a declared table alias / table position)
/// keeps its name — Oracle gives columns precedence over same-named
/// variables, so `SELECT result INTO result FROM t` must emit
/// `SELECT result INTO v_result FROM t`, never `SELECT v_result …`.
fn rename_reserved_vars(body: &str, ddl_schema: &FnTableSchema) -> String {
    // `RESULT|FOUND|STRICT <type-ish> … ;` at line start — the second token
    // must not be a SQL keyword (guards `result FROM t` continuations).
    static DECL_RE: OnceLock<Regex> = OnceLock::new();
    let decl_re =
        DECL_RE.get_or_init(|| Regex::new(r"(?im)^[ \t]*(RESULT|FOUND|STRICT)[ \t]+([A-Za-z_][\w$]*)").unwrap());
    let (masked, spans) = crate::generate::mapper::mask_sql_literals(body);
    let mut names: Vec<String> = Vec::new();
    for caps in decl_re.captures_iter(&masked) {
        let second = caps.get(2).unwrap().as_str();
        if is_decl_blocked_ident(second) {
            continue;
        }
        // The declaration must terminate (`;`/`:=`/`,`) on the same line.
        let whole = caps.get(0).unwrap();
        let rest = &masked[whole.end()..];
        let line_end = rest.find('\n').unwrap_or(rest.len());
        let tail = rest[..line_end].trim();
        if !(tail.contains(';') || tail.contains(":=") || tail.contains(',')) {
            continue;
        }
        let n = caps.get(1).unwrap().as_str().to_lowercase();
        if !names.contains(&n) {
            names.push(n);
        }
    }
    if names.is_empty() {
        return crate::generate::mapper::restore_sql_literals(&masked, &spans);
    }
    let regions = find_sql_regions(&masked, ddl_schema);
    let region_at = |pos: usize| -> Option<&SqlRegion> {
        regions.iter().filter(|r| pos >= r.start && pos < r.end).min_by_key(|r| r.end - r.start)
    };
    let mut s = masked;
    // Identifiers kept verbatim because the region's table set is
    // unknowable (DDL schema miss) — flagged in a trailing comment.
    let mut kept: Vec<String> = Vec::new();
    for n in names {
        let re = Regex::new(&format!("(?i)\\b{}\\b", regex::escape(&n))).unwrap();
        let mut out = String::with_capacity(s.len());
        let mut last = 0usize;
        for m in re.find_iter(&s) {
            let (ms, me) = (m.start(), m.end());
            let b = s.as_bytes();
            // `t.name` column refs and `x%NAME` attribute refs stay.
            if ms > 0 && (b[ms - 1] == b'.' || b[ms - 1] == b'%') {
                continue;
            }
            // `name.` qualifier position: keep when `name` is a table
            // alias or table name in scope; otherwise it's a
            // record-var/field qualifier → rename with the variable.
            if me < b.len() && b[me] == b'.' {
                let keep = region_at(ms).is_some_and(|r| r.aliases.contains(&n) || r.tables.contains(&n));
                if keep {
                    continue;
                }
            } else if let Some(r) = region_at(ms) {
                // Inside a SQL statement: INTO targets and VALUES row exprs
                // are variable positions; table positions (after
                // INTO/UPDATE/FROM/JOIN) and same-named columns/aliases
                // keep their names.
                let in_span = |spans_: &[(usize, usize)]| spans_.iter().any(|&(a, z)| ms >= a && ms < z);
                if in_span(&r.into_spans) || in_span(&r.values_spans) {
                    // variable position → rename
                } else {
                    let pw = prev_word(&s, ms);
                    if matches!(pw.as_str(), "into" | "update" | "from" | "join")
                        || r.aliases.contains(&n)
                        || r.cols.contains(&n)
                    {
                        continue;
                    }
                    // Schema cannot prove this isn't a same-named column
                    // of an unresolved table — keep the identifier
                    // verbatim and flag it for manual review rather than
                    // risk renaming a column reference.
                    if r.unknown_table {
                        if !kept.contains(&n) {
                            kept.push(n.clone());
                        }
                        continue;
                    }
                }
            }
            out.push_str(&s[last..ms]);
            out.push_str(&format!("v_{}", n));
            last = me;
        }
        out.push_str(&s[last..]);
        s = out;
    }
    if !kept.is_empty() {
        let list = kept.iter().map(|k| format!("'{k}'")).collect::<Vec<_>>().join(", ");
        let note = format!("\n  -- {list} 保留原名——DDL schema 未命中，疑似与表列同名，需人工确认\n");
        // Insert before the trailing END keyword so the note stays inside
        // the routine body.
        let pos = Regex::new(r"(?i)\bEND\s*$").unwrap().find(&s).map(|m| m.start()).unwrap_or(s.len());
        s.insert_str(pos, &note);
    }
    crate::generate::mapper::restore_sql_literals(&s, &spans)
}

/// Split `anchor%TYPE` / `anchor%ROWTYPE` (whitespace-insensitive) into
/// (anchor, is_rowtype). Returns None for other `%…` constructs.
fn split_percent_anchor(raw: &str) -> Option<(String, bool)> {
    let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    let (anchor, kind) = compact.split_once('%')?;
    let k = kind.to_ascii_lowercase();
    let rowtype = k.contains("rowtype");
    if !rowtype && !k.starts_with("type") {
        return None;
    }
    if anchor.is_empty() {
        return None;
    }
    Some((anchor.to_string(), rowtype))
}

/// Usage-based type inference for `%TYPE` anchors that miss the DDL schema.
/// `code` is the comment-stripped body (literals intact). Returns None when
/// usage is inconclusive.
fn infer_decl_type_from_usage(var: &str, code: &str) -> Option<&'static str> {
    let v = regex::escape(var);
    let any = |pats: &[&str]| {
        pats.iter().any(|p| {
            let full = p.replace("@V@", &v);
            Regex::new(&format!("(?i){full}")).map(|r| r.is_match(code)).unwrap_or(false)
        })
    };
    if any(&[
        r"\b@V@\s*::\s*(?:numeric|decimal|int|integer|bigint|smallint|float|double\s+precision|real)",
        r"\b@V@\s*(?:=|<>|<=|>=|<|>)\s*\d",
        r"\d\s*(?:=|<>|<=|>=|<|>)\s*\b@V@\b",
        r"\b@V@\s*[-+*/]\s*(?:\d|\()",
        r"\b(?:ROUND|TRUNC|ABS|FLOOR|CEIL|MOD|SIGN|POWER|SQRT|GREATEST|LEAST)\s*\([^()]*\b@V@\b",
        r"\bTO_NUMBER\s*\([^()]*\b@V@\b",
        r"\b@V@\s*,\s*[-+]?\d+(?:\.\d+)?\s*\)",
    ]) {
        return Some("numeric");
    }
    if any(&[
        r"\b@V@\s*::\s*(?:timestamp|timestamptz|date|time)\b",
        r"\b(?:TO_DATE|TO_TIMESTAMP|ADD_MONTHS|LAST_DAY|MONTHS_BETWEEN)\s*\([^()]*\b@V@\b",
        r"\b@V@\s*[-+]\s*INTERVAL\b",
    ]) {
        return Some("timestamp");
    }
    if any(&[
        r"\b@V@\s*::\s*(?:varchar|char|text|bpchar|character\s+varying)\b",
        r"\b@V@\s*\|\||\|\|\s*\b@V@\b",
        r"\b@V@\s+(?:NOT\s+)?(?:I?LIKE)\b",
        r"\b@V@\s+(?:NOT\s+)?IN\s*\(\s*'",
        r"\b@V@\s*:=\s*'",
        r"\b@V@\s*(?:=|<>)\s*'",
        r"'\s*(?:=|<>)\s*\b@V@\b",
        r"\b@V@\s*=\s*TO_CHAR\b|\bTO_CHAR\s*\([^()]*\)\s*=\s*\b@V@\b",
        r"\b(?:SUBSTR|SUBSTRB|INSTR|LENGTH|UPPER|LOWER|TRIM|LTRIM|RTRIM|REPLACE|LPAD|RPAD|TO_CHAR|INITCAP|SOUNDEX|POSITION|OVERLAY|TRANSLATE)\s*\([^()]*\b@V@\b",
    ]) {
        return Some("varchar");
    }
    None
}

/// Resolve an `%TYPE`/`%ROWTYPE` anchor to an openGauss type.
/// %ROWTYPE → the anchor's last segment (composite type = table/view name).
/// %TYPE → DDL schema hit → usage inference → column-name heuristic → text.
fn resolve_percent_type(anchor: &str, is_rowtype: bool, ddl_schema: &FnTableSchema, var: &str, usage: &str) -> String {
    if is_rowtype {
        return anchor.rsplit('.').next().unwrap_or(anchor).to_string();
    }
    if let Some((tbl, col)) = anchor.rsplit_once('.') {
        let tbl_last = tbl.rsplit('.').next().unwrap_or(tbl);
        if let Some(cols) = ddl_schema.get(&tbl_last.to_lowercase()) {
            if let Some(raw) = cols.get(&col.to_lowercase()) {
                if let Some(t) = oracle_type_to_pg(raw) {
                    return t;
                }
            }
        }
        if let Some(t) = infer_decl_type_from_usage(var, usage) {
            return t.to_string();
        }
        return crate::type_map::infer_sql_type_from_column_name(col).to_string();
    }
    infer_decl_type_from_usage(var, usage).unwrap_or("text").to_string()
}

/// Decl-anchored `%TYPE`/`%ROWTYPE` → resolved openGauss types (B4).
/// Runs on masked text; `usage` is the comment-stripped original body.
fn resolve_percent_types(body: &str, ddl_schema: &FnTableSchema, usage: &str) -> String {
    let (masked, spans) = crate::generate::mapper::mask_sql_literals(body);
    static DECL_RE: OnceLock<Regex> = OnceLock::new();
    let re = DECL_RE.get_or_init(|| {
        Regex::new(
            r"(?im)^([ \t]*[a-z_][\w$]*[ \t]+)((?:[a-z_][\w$]*[ \t]*\.[ \t]*)*[a-z_][\w$]*[ \t]*%(?:TYPE|ROWTYPE))",
        )
        .unwrap()
    });
    let mut out = String::with_capacity(masked.len());
    let mut last = 0usize;
    for m in re.find_iter(&masked) {
        let caps = re.captures(m.as_str()).unwrap();
        let g1 = caps.get(1).unwrap().as_str();
        let ident = g1.trim();
        if is_decl_blocked_ident(ident) {
            continue;
        }
        // Decl tail on the same line: `:=`, `;`, `,` or EOL.
        let rest = &masked[m.end()..];
        let line_end = rest.find('\n').unwrap_or(rest.len());
        let tail = rest[..line_end].trim_start();
        if !(tail.starts_with(":=") || tail.starts_with(';') || tail.starts_with(',') || tail.is_empty()) {
            continue;
        }
        let tyraw = caps.get(2).unwrap().as_str();
        let Some((anchor, rowtype)) = split_percent_anchor(tyraw) else { continue };
        let pg = resolve_percent_type(&anchor, rowtype, ddl_schema, ident, usage);
        out.push_str(&masked[last..m.start()]);
        out.push_str(g1);
        out.push_str(&pg);
        last = m.end();
    }
    out.push_str(&masked[last..]);
    crate::generate::mapper::restore_sql_literals(&out, &spans)
}

/// Common SQL/builtin names that must not be treated as procedure calls.
fn sql_builtin_name(n: &str) -> bool {
    matches!(
        n,
        "count"
            | "sum"
            | "avg"
            | "min"
            | "max"
            | "now"
            | "current_date"
            | "current_timestamp"
            | "localtimestamp"
            | "current_time"
            | "current_user"
            | "session_user"
            | "user"
            | "to_char"
            | "to_date"
            | "to_timestamp"
            | "to_number"
            | "coalesce"
            | "nullif"
            | "greatest"
            | "least"
            | "abs"
            | "round"
            | "trunc"
            | "mod"
            | "power"
            | "sqrt"
            | "exp"
            | "ln"
            | "log"
            | "floor"
            | "ceil"
            | "ceiling"
            | "sign"
            | "width_bucket"
            | "random"
            | "upper"
            | "lower"
            | "initcap"
            | "length"
            | "char_length"
            | "character_length"
            | "octet_length"
            | "bit_length"
            | "substr"
            | "substring"
            | "left"
            | "right"
            | "lpad"
            | "rpad"
            | "repeat"
            | "replace"
            | "reverse"
            | "translate"
            | "position"
            | "strpos"
            | "split_part"
            | "overlay"
            | "trim"
            | "btrim"
            | "ltrim"
            | "rtrim"
            | "concat"
            | "concat_ws"
            | "format"
            | "printf"
            | "quote_literal"
            | "quote_ident"
            | "chr"
            | "ascii"
            | "md5"
            | "encode"
            | "decode"
            | "convert"
            | "convert_from"
            | "convert_to"
            | "string_agg"
            | "array_agg"
            | "json_agg"
            | "jsonb_agg"
            | "exists"
            | "cast"
            | "extract"
            | "date_part"
            | "date_trunc"
            | "age"
            | "justify_days"
            | "justify_hours"
            | "justify_interval"
            | "make_date"
            | "make_time"
            | "make_timestamp"
            | "make_timestamptz"
            | "generate_series"
            | "unnest"
            | "row_number"
            | "rank"
            | "dense_rank"
            | "ntile"
            | "lag"
            | "lead"
            | "first_value"
            | "last_value"
            | "nth_value"
            | "percent_rank"
            | "cume_dist"
            | "json_build_object"
            | "jsonb_build_object"
            | "to_json"
            | "to_jsonb"
            | "isfinite"
            | "num_nonnulls"
            | "num_nulls"
            | "gcd"
            | "lcm"
            | "factorial"
            | "cbrt"
            | "degrees"
            | "radians"
            | "sin"
            | "cos"
            | "tan"
            | "asin"
            | "acos"
            | "atan"
            | "atan2"
            | "cot"
            | "pi"
            | "div"
            | "bool_and"
            | "bool_or"
            | "every"
            | "stddev"
            | "stddev_pop"
            | "stddev_samp"
            | "var_pop"
            | "var_samp"
            | "variance"
            | "corr"
            | "covar_pop"
            | "covar_samp"
            | "regr_slope"
            | "regr_intercept"
            | "regr_count"
            | "regr_r2"
            | "regr_avgx"
            | "regr_avgy"
            | "regr_sxx"
            | "regr_syy"
            | "regr_sxy"
            | "mode"
            | "percentile_cont"
            | "percentile_disc"
            | "get_byte"
            | "set_byte"
            | "get_bit"
            | "set_bit"
            | "bit_count"
            | "array_length"
            | "cardinality"
            | "array_to_string"
            | "string_to_array"
            | "regexp_replace"
            | "regexp_match"
            | "regexp_matches"
            | "regexp_split_to_array"
            | "regexp_split_to_table"
            | "similar_to"
            | "to_regclass"
            | "pg_typeof"
            | "txid_current"
            | "nextval"
            | "currval"
            | "setval"
            | "lastval"
            | "format_type"
            | "obj_description"
            | "col_description"
            | "has_table_privilege"
            | "has_schema_privilege"
            | "has_database_privilege"
            | "pg_backend_pid"
            | "pg_postmaster_start_time"
            | "version"
            | "current_setting"
            | "set_config"
            | "quote_nullable"
            | "parse_ident"
            | "to_regnamespace"
            | "to_regproc"
            | "to_regprocedure"
            | "to_regoper"
            | "to_regtype"
            | "pg_get_expr"
            | "pg_get_indexdef"
            | "pg_get_constraintdef"
            | "pg_get_viewdef"
            | "pg_get_functiondef"
            | "pg_get_triggerdef"
            | "pg_get_ruledef"
            | "pg_get_partkeydef"
            | "pg_get_statisticsobjdef"
            | "pg_get_statisticsobjdef_expressions"
            | "pg_relation_size"
            | "pg_total_relation_size"
            | "pg_table_size"
            | "pg_indexes_size"
            | "pg_database_size"
            | "pg_column_size"
            | "pg_size_pretty"
            | "pg_relation_filenode"
            | "pg_filenode_relation"
            | "pg_tablespace_location"
            | "pg_ls_dir"
            | "pg_read_file"
            | "pg_read_binary_file"
            | "pg_stat_file"
            | "pg_ls_logdir"
            | "pg_ls_waldir"
            | "pg_ls_tmpdir"
            | "pg_ls_archive_statusdir"
            | "pg_ls_replslotdir"
            | "pg_ls_logicalsnapdir"
            | "pg_ls_logicalmapdir"
            | "pg_ls_serialmapdir"
            | "pg_ls_snapshots"
            | "pg_current_logfile"
            | "pg_conf_load_time"
            | "inet_client_addr"
            | "inet_client_port"
            | "inet_server_addr"
            | "inet_server_port"
            | "pg_my_temp_schema"
            | "pg_is_other_temp_schema"
            | "pg_table_is_visible"
            | "pg_function_is_visible"
            | "pg_type_is_visible"
            | "pg_operator_is_visible"
            | "pg_opclass_is_visible"
            | "pg_conversion_is_visible"
            | "pg_collation_is_visible"
            | "pg_ts_config_is_visible"
            | "pg_ts_dict_is_visible"
            | "pg_ts_parser_is_visible"
            | "pg_ts_template_is_visible"
            | "txid_current_snapshot"
            | "pg_current_xact_id"
            | "pg_current_xact_id_if_assigned"
            | "pg_xact_commit_timestamp"
            | "pg_xact_commit_timestamp_origin"
            | "pg_last_xact_replay_timestamp"
            | "pg_last_committed_xact"
            | "pg_control_checkpoint"
            | "pg_control_recovery"
            | "pg_control_init"
            | "pg_control_system"
            | "pg_is_in_recovery"
            | "pg_last_wal_receive_lsn"
            | "pg_last_wal_replay_lsn"
            | "pg_last_xlog_receive_location"
            | "pg_last_xlog_replay_location"
            | "pg_wal_lsn_diff"
            | "pg_walfile_name"
            | "pg_walfile_name_offset"
    )
}

/// First in-body call that resolves to a non-function routine, if any —
/// openGauss cannot deploy a function that calls a procedure (no procedure
/// objects exist). Function-name hits and SQL builtins are ignored;
/// `prc_*`/`proc_*` prefixes always block.
fn blocked_proc_call(masked: &str, ctx: &FnTranslateCtx) -> Option<String> {
    for caps in call_re().captures_iter(masked) {
        let q = caps.get(1).map(|m| m.as_str());
        let n = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        if n.is_empty() {
            continue;
        }
        let nl = n.to_lowercase();
        let ql = q.map(|x| x.to_lowercase());
        let qkey = ql.as_ref().map(|qs| format!("{}.{}", qs, nl));
        // Known function def (bare or qualified) → not a procedure call.
        if ctx.fn_names.contains(&nl) || qkey.as_ref().is_some_and(|k| ctx.fn_names.contains(k)) {
            continue;
        }
        if nl.starts_with("prc_") || nl.starts_with("proc_") {
            return Some(n.to_string());
        }
        if qkey.as_ref().is_some_and(|k| ctx.proc_names.contains(k)) {
            return Some(n.to_string());
        }
        if ctx.proc_names.contains(&nl) && !sql_builtin_name(&nl) {
            return Some(n.to_string());
        }
    }
    None
}

/// Resolve the function RETURN type, including `%TYPE`/`%ROWTYPE` anchors.
fn resolve_return_type(raw: &str, ddl_schema: &FnTableSchema) -> Option<String> {
    let t = raw.trim();
    if t.contains('%') {
        let (anchor, kind) = t.split_once('%')?;
        let k = kind.trim().to_lowercase();
        if k.contains("rowtype") {
            let a: String = anchor.chars().filter(|c| !c.is_whitespace()).collect();
            return Some(a.rsplit('.').next().unwrap_or(&a).to_string());
        }
        if k.starts_with("type") {
            let a: String = anchor.chars().filter(|c| !c.is_whitespace()).collect();
            if let Some((tbl, col)) = a.rsplit_once('.') {
                let tbl_last = tbl.rsplit('.').next().unwrap_or(tbl);
                if let Some(cols) = ddl_schema.get(&tbl_last.to_lowercase()) {
                    if let Some(raw2) = cols.get(&col.to_lowercase()) {
                        if let Some(t2) = oracle_type_to_pg(raw2) {
                            return Some(t2);
                        }
                    }
                }
                return Some(crate::type_map::infer_sql_type_from_column_name(col).to_string());
            }
            return Some("text".to_string());
        }
        return None;
    }
    oracle_type_to_pg(t)
}

/// `translate_param` with `%TYPE`/`%ROWTYPE` resolution against the DDL
/// schema and the function body (for usage inference).
fn translate_param_ctx(p: &str, ddl_schema: &FnTableSchema, usage: &str) -> Option<String> {
    let p = p.trim();
    if p.is_empty() {
        return None;
    }
    let (head, default) = match find_top_level_keyword(p, "DEFAULT") {
        Some(i) => (&p[..i], Some(p[i + "DEFAULT".len()..].trim())),
        None => (p, None),
    };
    let head = head.trim();
    let mut rest = head;
    let mut mode = "";
    let first = rest.split_whitespace().next()?;
    let fu = first.to_ascii_uppercase();
    if fu == "IN" || fu == "OUT" || fu == "INOUT" || fu == "IN OUT" {
        mode = match fu.as_str() {
            "OUT" => "OUT",
            "INOUT" => "INOUT",
            _ => "IN",
        };
        rest = rest[first.len()..].trim_start();
        if mode == "IN" && rest.to_ascii_uppercase().starts_with("OUT ") {
            mode = "INOUT";
            rest = rest[4..].trim_start();
        }
    }
    let name_end = rest.find(|c: char| c.is_whitespace() || c == '(').unwrap_or(rest.len());
    if name_end == 0 {
        return None;
    }
    let name = &rest[..name_end];
    if !name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    let mut tail = rest[name_end..].trim();
    for (kw, m) in [("IN OUT", "INOUT"), ("OUT", "OUT"), ("IN", "IN"), ("INOUT", "INOUT")] {
        if tail.len() >= kw.len() && tail[..kw.len()].eq_ignore_ascii_case(kw) {
            let after = tail[kw.len()..].chars().next();
            if after.is_none() || after.is_some_and(|c| c.is_whitespace() || c == '(') {
                mode = m;
                tail = tail[kw.len()..].trim_start();
                break;
            }
        }
    }
    let pg_type = if tail.contains('%') {
        let (anchor, rowtype) = split_percent_anchor(tail)?;
        resolve_percent_type(&anchor, rowtype, ddl_schema, name, usage)
    } else {
        oracle_type_to_pg(tail)?
    };
    let mut out = String::new();
    if !mode.is_empty() && mode != "IN" {
        out.push_str(mode);
        out.push(' ');
    }
    out.push_str(name);
    out.push(' ');
    out.push_str(&pg_type);
    if let Some(d) = default {
        out.push_str(" DEFAULT ");
        out.push_str(d);
    }
    Some(out)
}

/// Mechanically migrate an Oracle-dialect function definition to an
/// openGauss-deployable `CREATE FUNCTION`. Accepts both standalone
/// `CREATE [OR REPLACE] FUNCTION …` text and package-body member
/// `FUNCTION … RETURN … IS … END [name];` fragments (produced by the
/// source-line slice in extract.rs). Returns None when the definition uses
/// constructs with no openGauss plpgsql equivalent.
pub fn translate_oracle_fn_ddl(ddl: &str) -> Option<String> {
    let schema = FnTableSchema::new();
    let fns = HashSet::new();
    let procs = HashSet::new();
    translate_oracle_fn_ddl_ctx(ddl, &FnTranslateCtx { ddl_schema: &schema, fn_names: &fns, proc_names: &procs })
}

/// Context-aware variant of [`translate_oracle_fn_ddl`].
pub fn translate_oracle_fn_ddl_ctx(ddl: &str, ctx: &FnTranslateCtx) -> Option<String> {
    translate_oracle_fn_ddl_diag(ddl, ctx).ok()
}

/// Byte length of leading whitespace + `--`/`/* */` comments — used to skip
/// trivia before header keywords (`) --c\n RETURN …`).
fn sql_trivia_len(s: &str) -> usize {
    let b = s.as_bytes();
    let mut i = 0;
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if s[i..].starts_with("--") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if s[i..].starts_with("/*") {
            match s[i..].find("*/") {
                Some(e) => {
                    i += e + 2;
                    continue;
                }
                None => return s.len(),
            }
        }
        return i;
    }
}

/// Diagnostic variant — `Err` carries a short tag naming the construct that
/// blocked deployment (used for per-entry FUNCTION_DEPLOYMENT_GAP reasons).
fn translate_oracle_fn_ddl_diag(ddl: &str, ctx: &FnTranslateCtx) -> Result<String, String> {
    let text = ddl.trim();
    if text.is_empty() {
        return Err("空 DDL".to_string());
    }
    let (masked_head, _) = crate::generate::mapper::mask_sql_literals(text);
    if let Some(tag) = hard_gap_tag(&masked_head) {
        return Err(format!("Oracle 专有构造 — {tag}"));
    }
    // Locate `FUNCTION` keyword; tolerate optional CREATE [OR REPLACE]
    // [EDITIONABLE|NONEDITIONABLE] prefix, leading comments, or bare member
    // form.
    let fn_kw = Regex::new(r"(?i)\bFUNCTION\b").unwrap();
    let Some(m) = fn_kw.find(text) else { return Err("缺少 FUNCTION 关键字".to_string()) };
    let prefix = text[..m.start()].trim();
    if !prefix.is_empty() {
        let create_ok =
            Regex::new(r"(?i)^CREATE(\s+OR\s+REPLACE)?(\s+EDITIONABLE|\s+NONEDITIONABLE)?$").unwrap().is_match(prefix);
        let comment_only = strip_sql_comments(prefix).trim().is_empty();
        if !create_ok && !comment_only {
            return Err("非 CREATE FUNCTION 头".to_string());
        }
    }
    let after_kw = &text[m.end()..];
    // Header: `name[(params)] RETURN type IS|AS body END [name];` — the
    // parameter list is optional (`FUNCTION f RETURN t IS …`).
    let ret_m = Regex::new(r"(?i)\bRETURN\b").unwrap().find(after_kw);
    let open = after_kw.find('(');
    let (name_raw, params_raw, rest) = match (open, ret_m) {
        // `RETURN` before any `(` → bare `FUNCTION name RETURN …` form.
        (None, Some(r)) => (after_kw[..r.start()].trim().to_string(), String::new(), &after_kw[r.start()..]),
        (Some(o), Some(r)) if r.start() < o => {
            (after_kw[..r.start()].trim().to_string(), String::new(), &after_kw[r.start()..])
        }
        (Some(o), _) => {
            let Some(close) = match_paren(after_kw, o) else {
                return Err("参数表括号不配对".to_string());
            };
            (
                after_kw[..o].trim().to_string(),
                strip_sql_comments(&after_kw[o + 1..close]),
                after_kw[close + 1..].trim_start(),
            )
        }
        (None, None) => return Err("缺少参数表与 RETURN".to_string()),
    };
    let name_re = Regex::new(r"(?i)^[a-z_][\w$]*(\s*\.\s*[a-z_][\w$]*)?$").unwrap();
    if !name_re.is_match(&name_raw) {
        return Err("函数名非法".to_string());
    }
    // Bare name for CREATE (schema qualifier stripped — functions deploy
    // into the itest current schema so unqualified `fnc_*()` call sites
    // resolve via search_path).
    let bare_name = name_raw.rsplit('.').next().unwrap().trim().to_string();
    // After `)` (or bare name): `RETURN <type> [modifiers] IS|AS <body> END [name];`
    // Oracle sources routinely put `--`/`/* */` comments between `)` and
    // `RETURN` — skip leading trivia before anchoring on RETURN.
    let trivia = sql_trivia_len(rest);
    let rest_head = &rest[trivia..];
    let ret_kw = Regex::new(r"(?i)^RETURN\b").unwrap();
    let Some(rm) = ret_kw.find(rest_head) else { return Err("缺少 RETURN 子句".to_string()) };
    let after_return = {
        let off = trivia + rm.end();
        let t2 = sql_trivia_len(&rest[off..]);
        rest[off + t2..].trim_start()
    };
    // Return type runs until the IS/AS body opener.
    let is_as = Regex::new(r"(?i)\b(IS|AS)\b").unwrap();
    let Some(im) = is_as.find(after_return) else { return Err("缺少 IS/AS 体分隔".to_string()) };
    let ret_type_raw = strip_sql_comments(&after_return[..im.start()]).trim().to_string();
    // Strip trailing Oracle function modifiers (DETERMINISTIC etc.).
    let Some(ret_type) = strip_return_modifiers(&ret_type_raw) else {
        return Err("RETURN 类型为空或含非法修饰".to_string());
    };
    let body_region = &after_return[im.end()..];
    // Body ends at the LAST top-level `END` keyword (function terminator);
    // inner `END IF;`/`END LOOP;` occur earlier. Require only an optional
    // routine name + `;` + `/` after it.
    let end_matches: Vec<_> = Regex::new(r"(?i)\bEND\b").unwrap().find_iter(body_region).collect();
    let Some(last_end) = end_matches.last() else { return Err("函数体缺少 END".to_string()) };
    let tail = body_region[last_end.end()..].trim();
    let tail_ok = Regex::new(r"(?i)^([a-z_][\w$]*)?\s*;?\s*/?\s*$").unwrap().is_match(tail);
    if !tail_ok {
        return Err("END 之后存在多余内容".to_string());
    }
    let body = &body_region[..last_end.end()];
    // Custom/qualified types in declarations have no openGauss equivalent —
    // reject before emitting (checked only in the declare section so SQL
    // column qualifiers like `t.col` do not false-positive).
    let decl_end = first_begin_pos(body).unwrap_or(body.len());
    if qualified_decl_re().is_match(&body[..decl_end]) {
        return Err("声明区使用限定自定义类型（schema.type）".to_string());
    }
    // Usage code for %TYPE inference: comments stripped, literals intact.
    let usage_code = strip_sql_comments(&rename_reserved_vars(body, ctx.ddl_schema));
    // Declaration types must be openGauss-valid or CREATE FUNCTION fails at
    // deploy time; unmappable decl types keep the function in GAP.
    let body = rename_reserved_vars(body, ctx.ddl_schema);
    // B4: %TYPE/%ROWTYPE anchors → DDL schema / usage / column-name / text.
    let body = resolve_percent_types(&body, ctx.ddl_schema, &usage_code);
    // B3: CONSTANT modifier dropped — before decl-type mapping so the
    // revealed Oracle type keyword is still rewritten.
    let body = rewrite_constant(&body);
    let Some(body) = fix_declaration_types(&body) else {
        return Err("声明类型无法映射为 openGauss 类型".to_string());
    };
    let body = rewrite_body_dialect(&body);
    // #166 r9: EXECUTE IMMEDIATE → plpgsql EXECUTE (USING/BULK/RETURNING
    // forms stay and are caught by the residual check below).
    let body = rewrite_execute_immediate(&body);
    // B1: NVL2 → CASE (DECODE stays native, issue #190).
    let body = rewrite_case_fns(&body);
    // Oracle '' ≡ NULL.
    let body = rewrite_empty_strings(&body);
    // B2: ROWNUM → LIMIT/OFFSET / row_number().
    let body = rewrite_rownum(&body)?;
    // B5: CURSOR … IS q → FOR .. IN q LOOP.
    let body = rewrite_cursor_for(&body);
    let body = unwrap_intervaltonum(&body);
    let body = rewrite_add_months(&body);
    let body = rewrite_todate_now(&body, &HashSet::new());
    // Whatever Oracle-only surface remains (unrewritable ROWNUM shapes,
    // FETCH/OPEN cursor ops, GOTO, procedure calls, …) keeps the function
    // in FUNCTION_DEPLOYMENT_GAP.
    let (res_masked, _) = crate::generate::mapper::mask_sql_literals(&body);
    if let Some(tag) = residual_gap_tag(&res_masked) {
        return Err(format!("重写后残留 Oracle 构造 — {tag}"));
    }
    if let Some(callee) = blocked_proc_call(&res_masked, ctx) {
        return Err(format!("函数体调用存储过程/非常规函数 — {callee}"));
    }
    let mut pg_params = Vec::new();
    if !params_raw.trim().is_empty() {
        for p in split_top_level_commas(&params_raw) {
            let Some(tp) = translate_param_ctx(&p, ctx.ddl_schema, &usage_code) else {
                return Err("参数类型无法映射为 openGauss 类型".to_string());
            };
            pg_params.push(tp);
        }
    }
    let Some(pg_ret) = resolve_return_type(&ret_type, ctx.ddl_schema) else {
        return Err("RETURN 类型无法映射为 openGauss 类型".to_string());
    };
    // openGauss plpgsql requires the DECLARE keyword before declarations
    // (Oracle IS-section decls have none) — inject it when the pre-BEGIN
    // section has real content beyond comments.
    let body = if decl_section_has_decls(&body) { format!("DECLARE\n{}", body) } else { body };
    let mut out = String::new();
    out.push_str("CREATE OR REPLACE FUNCTION ");
    out.push_str(&bare_name);
    out.push('(');
    out.push_str(&pg_params.join(", "));
    out.push_str(")\nRETURNS ");
    out.push_str(&pg_ret);
    out.push_str("\nLANGUAGE plpgsql\nAS $fn$\n");
    out.push_str(body.trim());
    out.push_str("\n$fn$;");
    Ok(out)
}

/// Drop Oracle routine modifiers trailing the RETURN type
/// (`RETURN NUMERIC DETERMINISTIC`, `RETURN VARCHAR2 PIPELINED`, …).
fn strip_return_modifiers(raw: &str) -> Option<String> {
    const MODS: &[&str] =
        &["deterministic", "parallel_enable", "pipelined", "result_cache", "aggregate", "callspec", "authid"];
    let mut type_part = raw.trim().to_string();
    loop {
        let lower = type_part.to_ascii_lowercase();
        let mut stripped = false;
        for m in MODS {
            if lower == *m || lower.ends_with(&format!(" {}", m)) {
                // Remove trailing modifier word.
                let idx = type_part.to_ascii_lowercase().rfind(m)?;
                type_part = type_part[..idx].trim_end().to_string();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    if type_part.is_empty() {
        None
    } else {
        Some(type_part)
    }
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
        // #166: mechanically translatable Oracle DDL is no longer a GAP —
        // it is rewritten to openGauss plpgsql and deployed. This fixture
        // uses DBMS_* (hard-reject surface), so it must stay GAP.
        let oracle_untranslatable = ORACLE_DDL.replace("BEGIN", "BEGIN\n  DBMS_OUTPUT.PUT_LINE('x');");
        let func = fn_def("BIGFUND", "FNC_COM_GETDAY", &oracle_untranslatable, "/src/fnc_com_getday.sql");
        let caller = proc_with_dml("PKG_CSBS", "prc_x", "INSERT INTO t SELECT fnc_com_getday('001','20240101')");
        let deps = analyze(&[pkg("PKG_CSBS", vec![caller]), pkg("BIGFUND", vec![func])], &[], &HashMap::new());
        assert_eq!(deps.deps.len(), 1);
        let d = &deps.deps[0];
        assert_eq!(d.function, "fnc_com_getday");
        assert!(!d.deployable);
        assert!(deps.deployable_ddls.is_empty());
        assert!(deployable_functions_sql(&deps).is_empty());
    }

    #[test]
    fn issue_166_oracle_ddl_translates_to_opengauss() {
        let func = fn_def("BIGFUND", "FNC_COM_GETDAY", ORACLE_DDL, "/src/fnc_com_getday.sql");
        let caller = proc_with_dml("PKG_CSBS", "prc_x", "INSERT INTO t SELECT fnc_com_getday('001','20240101')");
        let deps = analyze(&[pkg("PKG_CSBS", vec![caller]), pkg("BIGFUND", vec![func])], &[], &HashMap::new());
        assert_eq!(deps.deps.len(), 1);
        assert!(deps.deps[0].deployable, "{}", deps.deps[0].gap_reason);
        // Bare + schema-qualified variants (BIGFUND. qualifier → schema bigfund).
        assert_eq!(deps.deployable_ddls.len(), 2);
        let ddl = &deps.deployable_ddls[0];
        // Schema qualifier stripped; Oracle RETURN/IS → RETURNS/LANGUAGE plpgsql.
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION FNC_COM_GETDAY("), "{ddl}");
        assert!(ddl.contains("RETURNS varchar"), "{ddl}");
        assert!(ddl.contains("LANGUAGE plpgsql"), "{ddl}");
        assert!(ddl.contains("AS $fn$"), "{ddl}");
        assert!(ddl.contains("p_i_scdm varchar"), "{ddl}");
        assert!(ddl.contains("p_i_day varchar"), "{ddl}");
        assert!(ddl.contains("pkg_util_rate.fnc_com_getday"), "{ddl}");
        assert!(!ddl.contains("VARCHAR2"), "{ddl}");
        assert!(ddl.trim_end().ends_with("$fn$;"), "{ddl}");
    }

    #[test]
    fn issue_166_package_member_fragment_translates() {
        // Package-body member slice: `FUNCTION name(...) RETURN t IS … END;`
        // without CREATE prefix must also translate.
        let member = "FUNCTION getday(p_i_scdm IN VARCHAR2, p_i_day VARCHAR2)\n  RETURN VARCHAR2\n  IS\n  BEGIN\n    RETURN pkg_util.fnc_getday(p_i_scdm, p_i_day);\n  END getday;";
        let sql = translate_oracle_fn_ddl(member).expect("member fragment should translate");
        assert!(sql.contains("CREATE OR REPLACE FUNCTION getday("), "{sql}");
        assert!(sql.contains("p_i_scdm varchar"), "{sql}");
        assert!(sql.contains("RETURNS varchar"), "{sql}");
    }

    #[test]
    fn issue_155r4_dialect_rewrites_skip_string_literals() {
        // `'SYSDATE'`/`'NVL('`/`'FROM DUAL'` inside string literals must
        // survive verbatim; real occurrences outside literals still rewrite.
        let ddl = "CREATE OR REPLACE FUNCTION f() RETURN VARCHAR2 IS\nBEGIN\n  RETURN 'SYSDATE';\nEND;";
        let sql = translate_oracle_fn_ddl(ddl).expect("should translate");
        assert!(sql.contains("RETURN 'SYSDATE';"), "{sql}");
        assert!(!sql.contains("now()"), "{sql}");

        let ddl2 = "CREATE OR REPLACE FUNCTION g(p_x VARCHAR2) RETURN VARCHAR2 IS\nBEGIN\n  RETURN 'NVL(a,b) FROM DUAL';\nEND;";
        let sql2 = translate_oracle_fn_ddl(ddl2).expect("should translate");
        assert!(sql2.contains("RETURN 'NVL(a,b) FROM DUAL';"), "{sql2}");
        assert!(!sql2.contains("COALESCE("), "{sql2}");

        // Real (non-literal) occurrences still rewrite.
        let ddl3 = "CREATE OR REPLACE FUNCTION h() RETURN TIMESTAMP IS\nBEGIN\n  RETURN SYSDATE;\nEND;";
        let sql3 = translate_oracle_fn_ddl(ddl3).expect("should translate");
        assert!(sql3.contains("RETURN now();"), "{sql3}");
        let ddl4 = "CREATE OR REPLACE FUNCTION i(p_a VARCHAR2, p_b VARCHAR2) RETURN VARCHAR2 IS\nBEGIN\n  RETURN NVL(p_a, p_b);\nEND;";
        let sql4 = translate_oracle_fn_ddl(ddl4).expect("should translate");
        assert!(sql4.contains("COALESCE(p_a, p_b)"), "{sql4}");
    }

    #[test]
    fn issue_166_untranslatable_constructs_stay_gap() {
        for body in [
            "BEGIN GOTO done; <<done>> NULL; END;",
            // EXECUTE IMMEDIATE forms without a mechanical equivalent:
            // USING bind lists and FOR..IN cursor syntax stay GAP.
            "BEGIN EXECUTE IMMEDIATE 'SELECT :1' USING v_x; END;",
            "BEGIN FOR r IN EXECUTE IMMEDIATE v_q LOOP NULL; END LOOP; END;",
            "BEGIN DBMS_OUTPUT.PUT_LINE('x'); END;",
            // Explicit cursor ops have no mechanical equivalent.
            "CURSOR c IS SELECT 1 FROM t; v_x NUMBER; BEGIN OPEN c; FETCH c INTO v_x; CLOSE c; END;",
            // RETURN QUERY / SQL% attributes.
            "BEGIN RETURN QUERY SELECT 1 FROM t; END;",
            // Procedure call inside a function body.
            "BEGIN prc_some_proc(1); END;",
        ] {
            let ddl = format!("CREATE OR REPLACE FUNCTION f(a VARCHAR2) RETURN VARCHAR2 IS\n{body}\n/");
            assert!(translate_oracle_fn_ddl(&ddl).is_none(), "should reject: {body}");
        }
    }

    #[test]
    fn issue_166r9_execute_immediate_lowers_to_execute() {
        // Plain `EXECUTE IMMEDIATE expr;` / `… INTO v;` → plpgsql EXECUTE.
        let ddl = "CREATE OR REPLACE FUNCTION f(p_v VARCHAR2) RETURN VARCHAR2 IS\n  v_sql VARCHAR2(100) := 'select 1';\n  v_x NUMBER;\nBEGIN\n  EXECUTE IMMEDIATE v_sql;\n  EXECUTE IMMEDIATE 'SELECT 1' INTO v_x;\n  RETURN p_v;\nEND;";
        let sql = translate_oracle_fn_ddl(ddl).expect("should translate");
        assert!(sql.contains("EXECUTE v_sql;"), "{sql}");
        assert!(sql.contains("EXECUTE 'SELECT 1' INTO v_x;"), "{sql}");
        assert!(!sql.contains("IMMEDIATE"), "{sql}");
        // USING/BULK/RETURNING tails and FOR..IN cursor forms stay GAP.
        for body in [
            "BEGIN EXECUTE IMMEDIATE 'SELECT :1' USING p_v; END;",
            "BEGIN EXECUTE IMMEDIATE 'DELETE FROM t WHERE id=:1' USING p_v; END;",
            "BEGIN FOR r IN EXECUTE IMMEDIATE p_v LOOP NULL; END LOOP; END;",
        ] {
            let d = format!("CREATE OR REPLACE FUNCTION g(p_v VARCHAR2) RETURN VARCHAR2 IS\n{body}\n/");
            assert!(translate_oracle_fn_ddl(&d).is_none(), "should reject: {body}");
        }
    }

    #[test]
    fn pg_dialect_fn_is_deployed_to_both_artifacts() {
        let func = fn_def("UTIL", "FNC_NEXT_SEQ", PG_DDL, "/src/fnc_next_seq.sql");
        let caller = proc_with_dml("PKG_A", "prc_y", "SELECT fnc_next_seq() FROM dual");
        let deps = analyze(&[pkg("PKG_A", vec![caller]), pkg("UTIL", vec![func])], &[], &HashMap::new());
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
        let deps = analyze(&[pkg("PKG_B", vec![caller])], &[], &HashMap::new());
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
        let deps = analyze(&[pkg("PKG_C", vec![caller])], &[], &HashMap::new());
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
        let deps = analyze(&[pkg("PKG_D", vec![caller]), pkg("PKG_UTIL_RATE", vec![pm])], &[], &HashMap::new());
        assert_eq!(deps.deps.len(), 1);
        assert!(!deps.deps[0].deployable);
        assert!(deps.deps[0].gap_reason.contains("package member"), "{}", deps.deps[0].gap_reason);
    }

    #[test]
    fn proc_sql_fn_gaps_reports_only_gap_fns() {
        // #166: translatable Oracle DDL deploys, so the GAP fixture needs an
        // untranslatable construct (DBMS_*) to remain a gap.
        let oracle_gap = ORACLE_DDL.replace("BEGIN", "BEGIN\n  DBMS_OUTPUT.PUT_LINE('x');");
        let func = fn_def("BIGFUND", "FNC_COM_GETDAY", &oracle_gap, "/src/f.sql");
        let pg = fn_def("UTIL", "FNC_NEXT_SEQ", PG_DDL, "/src/g.sql");
        let caller = proc_with_dml(
            "PKG_E",
            "prc_u",
            "SELECT fnc_com_getday('001','20240101'), fnc_next_seq(), to_char(now(),'yyyymmdd') FROM t",
        );
        let deps = analyze(
            &[pkg("PKG_E", vec![caller.clone()]), pkg("BIGFUND", vec![func]), pkg("UTIL", vec![pg])],
            &[],
            &HashMap::new(),
        );
        let gaps = proc_sql_fn_gaps(&caller, &deps);
        assert_eq!(gaps, vec!["BIGFUND.FNC_COM_GETDAY".to_string()]);
    }

    #[test]
    fn issue_155r5_external_pkg_refs_flagged() {
        // Package constant used as a SQL value (`pkg_mt_constant.x`, no
        // `(` call) — no deployable object on target DB → flagged.
        let caller = proc_with_dml(
            "PKG_MT_HANDLE",
            "write_mt_content",
            "SELECT instr(#{pCode}, pkg_mt_constant.bound_left_char, -1) FROM sys_dummy",
        );
        let deps = analyze(&[pkg("PKG_MT_HANDLE", vec![caller.clone()])], &[], &HashMap::new());
        assert_eq!(proc_sql_external_refs(&caller, &deps), vec!["pkg_mt_constant.bound_left_char".to_string()]);

        // `pkg.fn(` calls belong to proc_sql_fn_gaps — not external refs.
        let caller2 = proc_with_dml("PKG_G", "prc_c", "SELECT pkg_util.fnc_com_getday('a','b') FROM t");
        let deps2 = analyze(&[pkg("PKG_G", vec![caller2.clone()])], &[], &HashMap::new());
        assert!(proc_sql_external_refs(&caller2, &deps2).is_empty());

        // Table-alias column refs and string literals never match.
        let caller3 =
            proc_with_dml("PKG_H", "prc_d", "SELECT t.inst_num, 'pkg_fake.const' FROM t WHERE t.x = pkg_fake.y");
        let deps3 = analyze(&[pkg("PKG_H", vec![caller3.clone()])], &[], &HashMap::new());
        assert_eq!(proc_sql_external_refs(&caller3, &deps3), vec!["pkg_fake.y".to_string()]);

        // Non-`pkg_` package qualifier (BIGFUND is a known package name).
        let caller4 = proc_with_dml("PKG_I", "prc_e", "SELECT bigfund.SUCC_INFO FROM t");
        let deps4 = analyze(&[pkg("PKG_I", vec![caller4.clone()]), pkg("BIGFUND", vec![])], &[], &HashMap::new());
        assert_eq!(proc_sql_external_refs(&caller4, &deps4), vec!["bigfund.SUCC_INFO".to_string()]);
    }

    #[test]
    fn filter_dropped_package_still_supplies_ddl() {
        let func = fn_def("BIGFUND", "FNC_COM_GETDAY", ORACLE_DDL, "/src/fnc_com_getday.sql");
        let caller = proc_with_dml("PKG_F", "prc_t", "SELECT fnc_com_getday('001','20240101') FROM t");
        // Function lives only in the dropped set — the dep must still resolve
        // (#166: this Oracle DDL is mechanically translatable → deployable).
        let deps = analyze(&[pkg("PKG_F", vec![caller])], &[pkg("BIGFUND", vec![func])], &HashMap::new());
        assert_eq!(deps.deps.len(), 1);
        assert!(deps.deps[0].deployable);
        assert!(deps.deps[0].source_file.ends_with("fnc_com_getday.sql"));
    }

    // ── #166 Phase 1/2 bucket fixtures ──

    fn translate(body: &str) -> Option<String> {
        let ddl = format!("CREATE OR REPLACE FUNCTION f(a VARCHAR2) RETURN VARCHAR2 IS\n{body}\n/");
        translate_oracle_fn_ddl(&ddl)
    }

    #[test]
    fn issue_166_b1_nvl2_becomes_case_decode_native() {
        let sql = translate("BEGIN RETURN NVL2(a, 'x', DECODE(b, '1', 'y', 'z')); END;")
            .expect("NVL2/DECODE should translate");
        assert!(sql.contains("CASE WHEN a IS NOT NULL THEN 'x'"), "{sql}");
        assert!(!sql.contains("NVL2"), "{sql}");
        // Issue #190: DECODE is native on openGauss and is no longer rewritten
        // (CASE was only equivalent under sql_compatibility=A).
        assert!(sql.contains("DECODE(b, '1', 'y', 'z')"), "{sql}");
    }

    #[test]
    fn issue_166_b2_rownum_becomes_limit() {
        // `AND rownum = 1` inside a subquery → LIMIT 1 on that query.
        let sql =
            translate("v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM (SELECT a FROM t WHERE a = 1 AND rownum = 1); END;")
                .expect("rownum predicate should translate");
        assert!(sql.contains("LIMIT 1"), "{sql}");
        assert!(!sql.contains("rownum"), "{sql}");
        // `WHERE rownum <= 1` sole condition → WHERE dropped, LIMIT added.
        let sql2 = translate("v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t WHERE rownum <= 1; END;")
            .expect("rownum<=1 should translate");
        assert!(sql2.contains("LIMIT 1"), "{sql2}");
        assert!(!sql2.contains("WHERE rownum"), "{sql2}");
        // Bare ROWNUM in SELECT list → row_number() over ().
        let sql3 = translate("BEGIN RETURN rownum; END;").expect("bare rownum should translate");
        assert!(sql3.contains("row_number() over ()"), "{sql3}");
        // `rownum > 5` → OFFSET 5.
        let sql4 = translate("v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t WHERE rownum > 5; END;")
            .expect("rownum>n should translate");
        assert!(sql4.contains("OFFSET 5"), "{sql4}");
    }

    #[test]
    fn issue_166_b3_constant_modifier_dropped() {
        let sql = translate("k1 CONSTANT NUMBER := 5;\nv_x NUMBER;\nBEGIN\nv_x := k1;\nEND;")
            .expect("CONSTANT should translate");
        assert!(!sql.contains("CONSTANT"), "{sql}");
        assert!(sql.contains("k1  numeric"), "{sql}");
        assert!(sql.contains("v_x numeric"), "{sql}");
    }

    #[test]
    fn issue_166_b4_percent_type_resolves_via_ddl_schema() {
        // %TYPE anchor resolved through the CREATE TABLE schema map.
        let mut schema = FnTableSchema::new();
        schema.insert(
            "par_sys_securities".to_string(),
            HashMap::from([("stock_kind".to_string(), "character varying(2)".to_string())]),
        );
        let ddl = "CREATE OR REPLACE FUNCTION f(p_x VARCHAR2) RETURN VARCHAR2 IS\n  v_kind par_sys_securities.stock_kind%TYPE;\nBEGIN\n  RETURN v_kind;\nEND;\n/";
        let schema_ref = &schema;
        let fns = HashSet::new();
        let procs = HashSet::new();
        let sql = translate_oracle_fn_ddl_ctx(
            ddl,
            &FnTranslateCtx { ddl_schema: schema_ref, fn_names: &fns, proc_names: &procs },
        )
        .expect("%TYPE should resolve via ddl schema");
        assert!(sql.contains("v_kind varchar(2)"), "{sql}");
        // %ROWTYPE → composite type = anchor's last segment.
        let ddl2 =
            "CREATE OR REPLACE FUNCTION f() RETURN par_sys_securities%ROWTYPE IS\nBEGIN\n  RETURN NULL;\nEND;\n/";
        let sql2 = translate_oracle_fn_ddl_ctx(
            ddl2,
            &FnTranslateCtx { ddl_schema: schema_ref, fn_names: &fns, proc_names: &procs },
        )
        .expect("%ROWTYPE return should resolve to composite type");
        assert!(sql2.contains("RETURNS par_sys_securities"), "{sql2}");
    }

    #[test]
    fn issue_166_b4_percent_type_usage_fallback() {
        // No DDL schema hit → usage inference (`:= '…'` → varchar).
        let ddl = "CREATE OR REPLACE FUNCTION f() RETURN VARCHAR2 IS\n  v_flag missing_tbl.col%TYPE := '1';\nBEGIN\n  RETURN v_flag;\nEND;\n/";
        let sql = translate_oracle_fn_ddl(ddl).expect("%TYPE usage fallback should translate");
        assert!(sql.contains("v_flag varchar"), "{sql}");
    }

    #[test]
    fn issue_166_b5_cursor_for_inlined() {
        let sql = translate(
            "v_x NUMBER; CURSOR c IS SELECT a FROM t WHERE a > 0; BEGIN FOR r IN c LOOP v_x := v_x + 1; END LOOP; END;",
        )
        .expect("cursor FOR..IN should inline the query");
        assert!(!sql.contains("CURSOR"), "{sql}");
        assert!(sql.contains("FOR r IN SELECT a FROM t WHERE a > 0 LOOP"), "{sql}");
    }

    #[test]
    fn issue_166_empty_string_is_null() {
        let sql = translate("v_x VARCHAR2(10) := ''; BEGIN IF v_x = '' THEN RETURN 'e'; END IF; END;")
            .expect("empty strings should translate");
        assert!(sql.contains(":= NULL"), "{sql}");
        assert!(sql.contains("v_x = NULL"), "{sql}");
        // Non-empty literals untouched.
        assert!(sql.contains("RETURN 'e'"), "{sql}");
    }

    #[test]
    fn issue_166_proc_call_blocks_deploy() {
        // A call to a known non-function routine can never deploy.
        let mut schema = FnTableSchema::new();
        let _ = &mut schema;
        let fns = HashSet::from(["fnc_ok".to_string()]);
        let procs = HashSet::from(["prc_bad".to_string(), "pkg_x.prc_bad".to_string()]);
        let ddl = "CREATE OR REPLACE FUNCTION f() RETURN NUMBER IS\nBEGIN\n  prc_bad(1);\n  RETURN 1;\nEND;\n/";
        let ctx = FnTranslateCtx { ddl_schema: &schema, fn_names: &fns, proc_names: &procs };
        assert!(translate_oracle_fn_ddl_ctx(ddl, &ctx).is_none());
        // Same call to a *function* name is fine.
        let ddl2 = "CREATE OR REPLACE FUNCTION f() RETURN NUMBER IS\nBEGIN\n  RETURN fnc_ok();\nEND;\n/";
        let sql2 = translate_oracle_fn_ddl_ctx(ddl2, &ctx).expect("function call should pass");
        assert!(sql2.contains("fnc_ok()"), "{sql2}");
    }

    #[test]
    fn issue_166_comment_between_paren_and_return() {
        // Real corpus shape: `) --comment\n RETURN type IS …` must not be
        // rejected as "missing RETURN".
        let ddl = "FUNCTION f(p_x IN VARCHAR2) --尾注释\n  RETURN NUMBER IS\nBEGIN\n  RETURN 1;\nEND f;";
        let sql = translate_oracle_fn_ddl(ddl).expect("comment before RETURN should translate");
        assert!(sql.contains("RETURNS numeric"), "{sql}");
        // And the diagnostic names a real blocker, not a phantom header error.
        let ddl2 = "FUNCTION g(p_x IN VARCHAR2) --c\n RETURN NUMBER IS\nBEGIN\n  prc_helper(1);\n  RETURN 1;\nEND g;";
        let schema = FnTableSchema::new();
        let fns = HashSet::new();
        let procs = HashSet::from(["prc_helper".to_string()]);
        let ctx = FnTranslateCtx { ddl_schema: &schema, fn_names: &fns, proc_names: &procs };
        assert!(translate_oracle_fn_ddl_ctx(ddl2, &ctx).is_none());
        assert_eq!(translate_oracle_fn_ddl_diag(ddl2, &ctx).unwrap_err(), "函数体调用存储过程/非常规函数 — prc_helper");
    }

    #[test]
    fn issue_166_no_paren_member_form() {
        // `FUNCTION f RETURN t IS …` without a parameter list.
        let member = "FUNCTION getflag RETURN NUMBER IS\nBEGIN\n  RETURN 1;\nEND getflag;";
        let sql = translate_oracle_fn_ddl(member).expect("no-paren member should translate");
        assert!(sql.contains("CREATE OR REPLACE FUNCTION getflag()"), "{sql}");
        assert!(sql.contains("RETURNS numeric"), "{sql}");
    }

    // ── r6 review blockers ──

    #[test]
    fn issue_166_r6_concat_empty_string_preserved() {
        // `a || ''` must NOT become `a || NULL` — openGauss `|| NULL` is
        // NULL while Oracle/openGauss `|| ''` preserves the other operand.
        let sql = translate("v_x VARCHAR2(100); BEGIN v_x := a || ''; END;").expect("concat with '' should translate");
        assert!(sql.contains("a || ''"), "{sql}");
        assert!(!sql.contains("|| NULL"), "{sql}");
        // Mid-chain operand.
        let sql2 = translate("v_x VARCHAR2(100); BEGIN v_x := 'pre' || a || '' || 'post'; END;")
            .expect("concat chain should translate");
        assert!(sql2.contains("|| '' ||"), "{sql2}");
        // Parenthesized operand.
        let sql3 = translate("v_x VARCHAR2(100); BEGIN v_x := a || (''); END;").expect("paren concat should translate");
        assert!(sql3.contains("|| ('')"), "{sql3}");
        // Safe positions still rewrite to NULL.
        let sql4 =
            translate("v_x VARCHAR2(10) := ''; BEGIN RETURN ''; END;").expect("assignment/return '' should translate");
        assert!(sql4.contains(":= NULL"), "{sql4}");
        assert!(sql4.contains("RETURN NULL"), "{sql4}");
        // '' as a call argument is NOT a concat operand → NULL (faithful:
        // Oracle passes NULL for '' args).
        let sql5 = translate("v_x VARCHAR2(100); BEGIN v_x := a || coalesce('', 'd'); END;")
            .expect("call arg '' should translate");
        assert!(sql5.contains("coalesce(NULL,"), "{sql5}");
    }

    #[test]
    fn issue_190_r6_decode_search_forms_pass_through() {
        // Issue #190: NULL-safe matching is openGauss DECODE's own semantics.
        // Emulating it with CASE was only equivalent under sql_compatibility=A
        // — in B/PG modes NULL and '' branches swap. The converter must keep
        // every DECODE form verbatim, including the `''` search literal.
        for (body, expect) in [
            ("DECODE(a, '', 'x', 'y')", "DECODE(a, '', 'x', 'y')"),
            ("DECODE(a, NULL, 'x', 'y')", "DECODE(a, NULL, 'x', 'y')"),
            ("DECODE(a, '', 'x', '1', 'y', 'z')", "DECODE(a, '', 'x', '1', 'y', 'z')"),
            ("DECODE(a, '1', 'x', 'y')", "DECODE(a, '1', 'x', 'y')"),
        ] {
            let sql = translate(&format!("BEGIN RETURN {body}; END;")).expect("DECODE should translate");
            assert!(sql.contains(expect), "expected `{expect}` verbatim in:\n{sql}");
            assert!(!sql.contains("CASE"), "DECODE must not become CASE:\n{sql}");
        }
    }

    // ---- Issue #190：函数 DDL 侧同样不得改写 openGauss 原生的 DECODE ----

    #[test]
    fn issue_190_fn_decode_passes_through() {
        // openGauss 原生支持 DECODE；改写成 CASE 在 B/PG 兼容模式下会把
        // NULL 与 '' 两个分支互换（A 模式才等价）。函数 DDL 与 mapper SQL
        // 必须同一口径，否则同一项目里两种语义并存。
        let sql = translate("BEGIN RETURN DECODE(a, '1', 'x', 'y'); END;").expect("DECODE should translate");
        assert!(sql.contains("DECODE(a, '1', 'x', 'y')"), "{sql}");
        assert!(!sql.contains("CASE"), "DECODE must not become CASE: {sql}");
    }

    #[test]
    fn issue_190_fn_decode_empty_search_keeps_literal() {
        // `''` 搜索值必须原样保留：rewrite_empty_strings 若把它改成 NULL，
        // 在非 A 模式下 DECODE 的匹配语义就被改写了。
        let sql = translate("BEGIN RETURN DECODE(a, '', 'x', 'y'); END;").expect("DECODE '' search should translate");
        assert!(sql.contains("DECODE(a, '', 'x', 'y')"), "{sql}");
        assert!(!sql.contains("DECODE(a, NULL"), "'{{}}' must stay literal inside DECODE: {sql}");
    }

    #[test]
    fn issue_190_fn_decode_null_search_keeps_literal() {
        let sql =
            translate("BEGIN RETURN DECODE(a, NULL, 'x', 'y'); END;").expect("DECODE NULL search should translate");
        assert!(sql.contains("DECODE(a, NULL, 'x', 'y')"), "{sql}");
    }

    #[test]
    fn issue_190_fn_decode_comment_before_args_keeps_literal() {
        // R2-1：`mask_sql_literals` 把注释替换成 `\x00<idx>\x00` 哨兵，回扫
        // 必须跳过哨兵，否则 `DECODE /* c */ (a, '', …)` 会被判成「不在
        // DECODE 参数位」，`''` 被改成 NULL（B/PG 下语义反转）。
        for body in ["DECODE /* c */ (a, '', 'x', 'y')", "DECODE -- c\n(a, '', 'x', 'y')"] {
            let sql = translate(&format!("BEGIN RETURN {body}; END;")).expect("DECODE should translate");
            assert!(!sql.contains("NULL"), "comment must not break the DECODE guard:\n{sql}");
            assert!(sql.contains("''"), "empty search literal must survive:\n{sql}");
        }
    }

    #[test]
    fn issue_190_fn_decode_grouping_paren_keeps_literal() {
        // 最内层是纯分组括号时，仍应算作 DECODE 参数位。
        let sql = translate("BEGIN RETURN DECODE(a, (''), 'x', 'y'); END;").expect("DECODE should translate");
        assert!(!sql.contains("NULL"), "{sql}");
    }

    #[test]
    fn issue_190_fn_decode_inner_call_argument_is_null_normalised() {
        // 最内层**调用**不是 DECODE 时，`''` 按 Oracle 语义归一为 NULL
        // （`upper('')` 在 Oracle 是 `upper(NULL)`，B/PG 下不是）。
        let sql = translate("BEGIN RETURN DECODE(a, upper(''), 'x', 'y'); END;").expect("DECODE should translate");
        assert!(!sql.contains("upper('')"), "inner call argument must become NULL:\n{sql}");
    }

    #[test]
    fn issue_190_nvl2_empty_condition_becomes_null() {
        // R2-3：openGauss 没有 nvl2，必须转 CASE；arg0 的 `''` 必须先在生成
        // CASE 之前归一为 NULL，否则它落在 WHEN 操作数位被保护，B/PG 模式下
        // `'' IS NOT NULL` = true，与 Oracle 结果相反。
        let sql = translate("BEGIN RETURN NVL2('', 'x', 'y'); END;").expect("NVL2 should translate");
        assert!(sql.contains("WHEN NULL IS NOT NULL"), "{sql}");
        assert!(!sql.contains("WHEN ''"), "{sql}");
        // 嵌套在 DECODE 参数里也必须归一。
        let sql2 = translate("BEGIN RETURN DECODE(a, NVL2('', 'x', 'y'), 'p', 'q'); END;")
            .expect("nested NVL2 should translate");
        assert!(!sql2.contains("WHEN ''"), "{sql2}");
    }

    #[test]
    fn issue_190_nvl2_empty_concat_operand_keeps_literal() {
        // `NVL2(a || '', …)`：concat 操作数必须保字面量——`x || ''` 在 A/B/PG
        // 三模式都等于 x，改成 `x || NULL` 在 B/PG 下会变 NULL。
        let sql = translate("BEGIN RETURN NVL2(a || '', 'x', 'y'); END;").expect("NVL2 should translate");
        assert!(sql.contains("|| ''"), "concat operand must keep its literal:\n{sql}");
    }

    #[test]
    fn issue_166_r6_case_compare_empty_string_kept() {
        // '' inside CASE compare positions stays literal (Oracle/openGauss
        // NULL-vs-'' semantics differ there); outside CASE it rewrites.
        let sql = translate("v_x VARCHAR2(10); BEGIN v_x := CASE WHEN a = '' THEN 'e' ELSE 'o' END; END;")
            .expect("CASE compare '' should translate");
        assert!(sql.contains("a = ''"), "{sql}");
        // Simple-CASE WHEN operand.
        let sql2 = translate("v_x VARCHAR2(10); BEGIN v_x := CASE a WHEN '' THEN 'e' ELSE 'o' END; END;")
            .expect("simple CASE '' operand should translate");
        assert!(sql2.contains("WHEN ''"), "{sql2}");
        // Plain comparison outside CASE still rewrites ('' ≡ NULL faithful).
        let sql3 = translate("v_x VARCHAR2(10); BEGIN IF a = '' THEN v_x := 'e'; END IF; END;")
            .expect("plain compare should translate");
        assert!(sql3.contains("a = NULL"), "{sql3}");
    }

    #[test]
    fn issue_166_r6_rownum_dynamic_fails_closed() {
        // `rownum <= a` / `rownum <= '1'` must GAP — never emit
        // `row_number() over () <= …` (window fn illegal in WHERE).
        assert!(translate("v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t WHERE rownum <= a; END;").is_none());
        assert!(translate("v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t WHERE rownum <= '1'; END;").is_none());
        assert!(translate("v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t WHERE rownum = a; END;").is_none());
        // Diagnostic grade carries the rownum_dynamic tag.
        let ddl2 = "CREATE OR REPLACE FUNCTION f(a VARCHAR2) RETURN VARCHAR2 IS\nv_x NUMBER;\nBEGIN\n  SELECT 1 INTO v_x FROM t WHERE rownum <= a;\n  RETURN 'x';\nEND;\n/";
        let schema = FnTableSchema::new();
        let fns = HashSet::new();
        let procs = HashSet::new();
        let ctx = FnTranslateCtx { ddl_schema: &schema, fn_names: &fns, proc_names: &procs };
        let err = translate_oracle_fn_ddl_diag(ddl2, &ctx).unwrap_err();
        assert!(err.contains("rownum_dynamic"), "{err}");
    }

    #[test]
    fn issue_166_r6_rownum_and_sibling_annotates_limit() {
        // `WHERE a='x' AND rownum=1` → `WHERE a='x' LIMIT 1` — the DDL must
        // carry the semantic-difference annotation.
        let sql = translate("v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t WHERE a = 'x' AND rownum = 1; END;")
            .expect("rownum=1 with sibling predicate should translate");
        assert!(sql.contains("LIMIT 1"), "{sql}");
        assert!(sql.contains("先赋行号"), "{sql}"); // semantic-diff annotation
                                                    // Sole `WHERE rownum <= 1` → LIMIT without annotation.
        let sql2 = translate("v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t WHERE rownum <= 1; END;")
            .expect("sole rownum predicate should translate");
        assert!(sql2.contains("LIMIT 1"), "{sql2}");
        assert!(!sql2.contains("先赋行号"), "{sql2}");
    }

    #[test]
    fn issue_166_r6_reserved_var_keeps_column_refs() {
        // `result` declared var + same-named column of t: the SELECT-list
        // reference is a COLUMN (kept), the INTO target is the VARIABLE
        // (renamed). Regression for `SELECT v_result INTO v_result`.
        let mut schema = FnTableSchema::new();
        schema.insert(
            "t".to_string(),
            HashMap::from([
                ("result".to_string(), "varchar(10)".to_string()),
                ("a".to_string(), "numeric".to_string()),
            ]),
        );
        let ddl = "CREATE OR REPLACE FUNCTION f() RETURN VARCHAR2 IS\n  result VARCHAR2(10);\nBEGIN\n  SELECT result INTO result FROM t;\n  RETURN result;\nEND;\n/";
        let fns = HashSet::new();
        let procs = HashSet::new();
        let sql = translate_oracle_fn_ddl_ctx(
            ddl,
            &FnTranslateCtx { ddl_schema: &schema, fn_names: &fns, proc_names: &procs },
        )
        .expect("reserved-var/column collision should translate");
        assert!(sql.contains("SELECT result INTO v_result FROM t"), "{sql}");
        assert!(sql.contains("RETURN v_result"), "{sql}");
        assert!(sql.contains("v_result"), "{sql}");
        // Qualified column ref `t.result` untouched; var exprs renamed.
        let ddl2 = "CREATE OR REPLACE FUNCTION f() RETURN VARCHAR2 IS\n  result VARCHAR2(10);\nBEGIN\n  SELECT t.result INTO result FROM t;\n  result := result || 'x';\n  RETURN result;\nEND;\n/";
        let sql2 = translate_oracle_fn_ddl_ctx(
            ddl2,
            &FnTranslateCtx { ddl_schema: &schema, fn_names: &fns, proc_names: &procs },
        )
        .expect("qualified ref should translate");
        assert!(sql2.contains("SELECT t.result INTO v_result FROM t"), "{sql2}");
        assert!(sql2.contains("v_result := v_result || 'x'"), "{sql2}");
    }

    // ── r7 review items ──

    #[test]
    fn issue_166_r7_rownum_forms_fail_closed() {
        // Only `rownum <op> <数字字面量>` single comparisons may rewrite;
        // BETWEEN/IN and every other non-comparison shape fail closed.
        for body in [
            "v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t WHERE rownum BETWEEN 1 AND 5; END;",
            "v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t WHERE rownum IN (1, 2); END;",
            "v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t WHERE rownum IS NOT NULL; END;",
            "v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t WHERE rownum = a; END;",
        ] {
            assert!(translate(body).is_none(), "should GAP: {body}");
        }
        // Numeric-literal single comparison still becomes LIMIT.
        let sql = translate("v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t WHERE rownum <= 5; END;")
            .expect("literal rownum comparison should translate");
        assert!(sql.contains("LIMIT 5"), "{sql}");
        assert!(!sql.contains("row_number() over () BETWEEN"), "{sql}");
        assert!(!sql.contains("row_number() over () IN"), "{sql}");
        // Bare ROWNUM in predicate position (`WHERE x = rownum`) must not
        // emit a window function into WHERE either.
        assert!(translate("v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t WHERE a = rownum; END;").is_none());
        // …while value positions still translate.
        let sql2 = translate("BEGIN RETURN rownum; END;").expect("bare rownum in RETURN should translate");
        assert!(sql2.contains("row_number() over ()"), "{sql2}");
        let sql3 = translate("v_x NUMBER; BEGIN SELECT 1 INTO v_x FROM t ORDER BY rownum; END;")
            .expect("ORDER BY rownum should translate");
        assert!(sql3.contains("row_number() over ()"), "{sql3}");
    }

    #[test]
    fn issue_166_r7_reserved_var_no_schema_is_conservative() {
        // Empty DDL schema: the region's tables are unknowable, so bare
        // identifiers that are not confirmed variable positions (INTO
        // target / VALUES expr) must keep their names and be flagged —
        // never renamed on a guess.
        let ddl = "CREATE OR REPLACE FUNCTION f() RETURN VARCHAR2 IS\n  result VARCHAR2(10);\nBEGIN\n  SELECT result INTO result FROM t WHERE result = 'x';\n  RETURN result;\nEND;\n/";
        let sql = translate_oracle_fn_ddl(ddl).expect("no-schema reserved var should still translate");
        // Declaration + non-SQL references rename; INTO target renames;
        // SELECT-list and WHERE bare refs keep `result` verbatim.
        assert!(sql.contains("v_result varchar"), "{sql}");
        assert!(sql.contains("SELECT result INTO v_result FROM t WHERE result = 'x'"), "{sql}");
        assert!(sql.contains("RETURN v_result"), "{sql}");
        // Manual-review note is emitted for the kept identifiers.
        assert!(sql.contains("需人工确认"), "{sql}");
        assert!(sql.contains("'result'"), "{sql}");
    }
}
