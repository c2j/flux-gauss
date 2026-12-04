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
fn deploy_base_sql(d: &FnDef) -> Option<String> {
    if is_deployable_ddl(&d.ddl) {
        Some(normalize_ddl(&d.ddl))
    } else {
        translate_oracle_fn_ddl(&d.ddl)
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
fn classify(defs: &[usize], index: &[FnDef], good: &HashSet<usize>) -> (bool, String, String, String) {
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
        "Oracle PL/SQL 方言 DDL — 机械转换不可行（Oracle 专有构造），需人工迁移".to_string()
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
    for p in packages.iter().chain(dropped.iter()) {
        out.package_names.insert(p.package_name.to_lowercase());
    }

    // #166: candidate deploy SQL per def, then fixpoint — openGauss compiles
    // plpgsql bodies at CREATE time, so a function is deployable only when
    // every user-function it calls in-body is itself deployable.
    let bases: Vec<Option<String>> = out.defs.iter().map(deploy_base_sql).collect();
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
                            let (deployable, reason, display, src) = classify(&ix, &out.defs, &out.good_defs);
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
                    let (deployable, _, display, _) = classify(&ix, &deps.defs, &deps.good_defs);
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

/// Constructs with no openGauss plpgsql equivalent — presence forces GAP.
fn untranslatable_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b%TYPE\b|\b%ROWTYPE\b|\bDBMS_[A-Z0-9_]*|\bUTL_[A-Z0-9_]*|\bPRAGMA\b|AUTONOMOUS_TRANSACTION|\bXMLTYPE\b|\bNVL2\s*\(|\bDECODE\s*\(|\bROWNUM\b|\bGOTO\b|EXECUTE\s+IMMEDIATE|\bSQLERRM\b|\bSQLCODE\b|\bCURSOR\b|\bCONSTANT\b",
        )
        .unwrap()
    })
}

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

/// Rewrite one Oracle parameter (`name [IN|OUT|IN OUT] type [DEFAULT e]`,
/// or PG-style `[mode] name type`) into openGauss arg syntax.
fn translate_param(p: &str) -> Option<String> {
    let p = p.trim();
    if p.is_empty() {
        return None;
    }
    // Split off DEFAULT at top level.
    let (head, default) = match find_top_level_keyword(p, "DEFAULT") {
        Some(i) => (&p[..i], Some(p[i + "DEFAULT".len()..].trim())),
        None => (p, None),
    };
    let head = head.trim();
    // First token: name or leading mode keyword.
    let mut rest = head;
    let mut mode = "";
    let first = rest.split_whitespace().next()?;
    let fu = first.to_ascii_uppercase();
    if fu == "IN" || fu == "OUT" || fu == "INOUT" || fu == "IN OUT" {
        // PG-style mode-first; "IN OUT" arrives as two tokens — handle below.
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
    // Now `rest` = `name [mode] type` (Oracle) or `name type`.
    let name_end = rest.find(|c: char| c.is_whitespace() || c == '(').unwrap_or(rest.len());
    if name_end == 0 {
        return None;
    }
    let name = &rest[..name_end];
    if !name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    let mut tail = rest[name_end..].trim();
    // Oracle post-name mode keyword.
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
    let pg_type = oracle_type_to_pg(tail)?;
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

/// `INTERVALTONUM(a - b)` on Oracle dates → PG `date - date` already yields
/// integer days, so unwrap the call to its argument.
fn unwrap_intervaltonum(body: &str) -> String {
    let mut s = body.to_string();
    let re = Regex::new(r"(?i)\bINTERVALTONUM\s*\(").unwrap();
    while let Some(m) = re.find(&s) {
        let open = m.end() - 1;
        let Some(close) = match_paren(&s, open) else { break };
        let inner = &s[open + 1..close];
        s.replace_range(m.start()..=close, &format!("({})", inner));
    }
    s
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

/// Mechanically migrate an Oracle-dialect function definition to an
/// openGauss-deployable `CREATE FUNCTION`. Accepts both standalone
/// `CREATE [OR REPLACE] FUNCTION …` text and package-body member
/// `FUNCTION … RETURN … IS … END [name];` fragments (produced by the
/// source-line slice in extract.rs). Returns None when the definition uses
/// constructs with no openGauss plpgsql equivalent.
pub fn translate_oracle_fn_ddl(ddl: &str) -> Option<String> {
    let text = ddl.trim();
    if text.is_empty() || untranslatable_re().is_match(text) {
        return None;
    }
    // Locate `FUNCTION` keyword; tolerate optional CREATE [OR REPLACE]
    // [EDITIONABLE|NONEDITIONABLE] prefix, or bare member form.
    let fn_kw = Regex::new(r"(?i)\bFUNCTION\b").unwrap();
    let m = fn_kw.find(text)?;
    let prefix = text[..m.start()].trim();
    if !prefix.is_empty() {
        let ok =
            Regex::new(r"(?i)^CREATE(\s+OR\s+REPLACE)?(\s+EDITIONABLE|\s+NONEDITIONABLE)?$").unwrap().is_match(prefix);
        if !ok {
            return None;
        }
    }
    let after_kw = &text[m.end()..];
    // Name: `[schema.]name` up to `(`.
    let open = after_kw.find('(')?;
    let name_raw = after_kw[..open].trim();
    let name_re = Regex::new(r"(?i)^[a-z_][\w$]*(\s*\.\s*[a-z_][\w$]*)?$").unwrap();
    if !name_re.is_match(name_raw) {
        return None;
    }
    // Bare name for CREATE (schema qualifier stripped — functions deploy
    // into the itest current schema so unqualified `fnc_*()` call sites
    // resolve via search_path).
    let bare_name = name_raw.rsplit('.').next().unwrap().trim().to_string();
    let close = match_paren(after_kw, open)?;
    let params_raw = strip_sql_comments(&after_kw[open + 1..close]);
    let mut pg_params = Vec::new();
    if !params_raw.trim().is_empty() {
        for p in split_top_level_commas(&params_raw) {
            pg_params.push(translate_param(&p)?);
        }
    }
    // After `)`: `RETURN <type> [modifiers] IS|AS <body> END [name];`
    let rest = after_kw[close + 1..].trim_start();
    let ret_kw = Regex::new(r"(?i)^RETURN\b").unwrap();
    let rm = ret_kw.find(rest)?;
    let after_return = rest[rm.end()..].trim_start();
    // Return type runs until the IS/AS body opener.
    let is_as = Regex::new(r"(?i)\b(IS|AS)\b").unwrap();
    let im = is_as.find(after_return)?;
    let ret_type_raw = after_return[..im.start()].trim();
    // Strip trailing Oracle function modifiers (DETERMINISTIC etc.).
    let ret_type = strip_return_modifiers(ret_type_raw)?;
    let pg_ret = oracle_type_to_pg(&ret_type)?;
    let body_region = &after_return[im.end()..];
    // Body ends at the LAST top-level `END` keyword (function terminator);
    // inner `END IF;`/`END LOOP;` occur earlier. Require only an optional
    // routine name + `;` + `/` after it.
    let end_matches: Vec<_> = Regex::new(r"(?i)\bEND\b").unwrap().find_iter(body_region).collect();
    let last_end = end_matches.last()?;
    let tail = body_region[last_end.end()..].trim();
    let tail_ok = Regex::new(r"(?i)^([a-z_][\w$]*)?\s*;?\s*/?\s*$").unwrap().is_match(tail);
    if !tail_ok {
        return None;
    }
    let body = &body_region[..last_end.end()];
    // Custom/qualified types in declarations have no openGauss equivalent —
    // reject before emitting (checked only in the declare section so SQL
    // column qualifiers like `t.col` do not false-positive).
    let decl_end = first_begin_pos(body).unwrap_or(body.len());
    if qualified_decl_re().is_match(&body[..decl_end]) {
        return None;
    }
    // Declaration types must be openGauss-valid or CREATE FUNCTION fails at
    // deploy time; unmappable decl types keep the function in GAP.
    let body = fix_declaration_types(body)?;
    let body = rewrite_body_dialect(&body);
    let body = unwrap_intervaltonum(&body);
    let body = rewrite_add_months(&body);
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
    Some(out)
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
        // uses `%TYPE`, which has no equivalent, so it must stay GAP.
        let oracle_untranslatable = ORACLE_DDL.replace("RETURN VARCHAR2 IS", "RETURN t%ROWTYPE IS");
        let func = fn_def("BIGFUND", "FNC_COM_GETDAY", &oracle_untranslatable, "/src/fnc_com_getday.sql");
        let caller = proc_with_dml("PKG_CSBS", "prc_x", "INSERT INTO t SELECT fnc_com_getday('001','20240101')");
        let deps = analyze(&[pkg("PKG_CSBS", vec![caller]), pkg("BIGFUND", vec![func])], &[]);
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
        let deps = analyze(&[pkg("PKG_CSBS", vec![caller]), pkg("BIGFUND", vec![func])], &[]);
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
            "v_x t%TYPE; BEGIN NULL; END;",
            "BEGIN DBMS_OUTPUT.PUT_LINE('x'); END;",
            "CURSOR c IS SELECT 1 FROM t; BEGIN NULL; END;",
            "BEGIN GOTO done; <<done>> NULL; END;",
            "BEGIN EXECUTE IMMEDIATE 'SELECT 1'; END;",
        ] {
            let ddl = format!("CREATE OR REPLACE FUNCTION f(a VARCHAR2) RETURN VARCHAR2 IS\n{body}\n/");
            assert!(translate_oracle_fn_ddl(&ddl).is_none(), "should reject: {body}");
        }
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
        // #166: translatable Oracle DDL deploys, so the GAP fixture needs an
        // untranslatable construct (%ROWTYPE) to remain a gap.
        let oracle_gap = ORACLE_DDL.replace("RETURN VARCHAR2 IS", "RETURN t%ROWTYPE IS");
        let func = fn_def("BIGFUND", "FNC_COM_GETDAY", &oracle_gap, "/src/f.sql");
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
    fn issue_155r5_external_pkg_refs_flagged() {
        // Package constant used as a SQL value (`pkg_mt_constant.x`, no
        // `(` call) — no deployable object on target DB → flagged.
        let caller = proc_with_dml(
            "PKG_MT_HANDLE",
            "write_mt_content",
            "SELECT instr(#{pCode}, pkg_mt_constant.bound_left_char, -1) FROM sys_dummy",
        );
        let deps = analyze(&[pkg("PKG_MT_HANDLE", vec![caller.clone()])], &[]);
        assert_eq!(proc_sql_external_refs(&caller, &deps), vec!["pkg_mt_constant.bound_left_char".to_string()]);

        // `pkg.fn(` calls belong to proc_sql_fn_gaps — not external refs.
        let caller2 = proc_with_dml("PKG_G", "prc_c", "SELECT pkg_util.fnc_com_getday('a','b') FROM t");
        let deps2 = analyze(&[pkg("PKG_G", vec![caller2.clone()])], &[]);
        assert!(proc_sql_external_refs(&caller2, &deps2).is_empty());

        // Table-alias column refs and string literals never match.
        let caller3 =
            proc_with_dml("PKG_H", "prc_d", "SELECT t.inst_num, 'pkg_fake.const' FROM t WHERE t.x = pkg_fake.y");
        let deps3 = analyze(&[pkg("PKG_H", vec![caller3.clone()])], &[]);
        assert_eq!(proc_sql_external_refs(&caller3, &deps3), vec!["pkg_fake.y".to_string()]);

        // Non-`pkg_` package qualifier (BIGFUND is a known package name).
        let caller4 = proc_with_dml("PKG_I", "prc_e", "SELECT bigfund.SUCC_INFO FROM t");
        let deps4 = analyze(&[pkg("PKG_I", vec![caller4.clone()]), pkg("BIGFUND", vec![])], &[]);
        assert_eq!(proc_sql_external_refs(&caller4, &deps4), vec!["bigfund.SUCC_INFO".to_string()]);
    }

    #[test]
    fn filter_dropped_package_still_supplies_ddl() {
        let func = fn_def("BIGFUND", "FNC_COM_GETDAY", ORACLE_DDL, "/src/fnc_com_getday.sql");
        let caller = proc_with_dml("PKG_F", "prc_t", "SELECT fnc_com_getday('001','20240101') FROM t");
        // Function lives only in the dropped set — the dep must still resolve
        // (#166: this Oracle DDL is mechanically translatable → deployable).
        let deps = analyze(&[pkg("PKG_F", vec![caller])], &[pkg("BIGFUND", vec![func])]);
        assert_eq!(deps.deps.len(), 1);
        assert!(deps.deps[0].deployable);
        assert!(deps.deps[0].source_file.ends_with("fnc_com_getday.sql"));
    }
}
