//! Issue #153 r6-5: 未迁移范围显式清单。
//!
//! Scans the *generated* `src/main/java/**Service.java` artifacts for
//! residual markers that mean "this routine was NOT fully migrated":
//!
//! - `TOBEFIX` / `TOBEFIX:` — unresolved symbol degraded fail-open
//! - `fluxgaussUnresolvedFn("fn", "caller", line)` — unresolved function stub call
//! - `// CALL ...` — cross-procedure call commented out (procedure not found /
//!   arity mismatch / missing callee in the parsed closure)
//! - `procedure not found` — the specific commented-CALL reason
//!
//! Every hit is attributed to the enclosing service method → procedure
//! (`pkg.proc`) so the report can list caller→callee→reason→source. These
//! items are explicitly *not* migrated-success entries.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::naming::{java_method_name, package_to_classname};
use crate::types::PackageInfo;

/// Marker kind buckets — kept as `&'static str` so report rendering can
/// match on them without allocating.
pub const KIND_TOBEFIX: &str = "tobefix";
pub const KIND_UNRESOLVED_FN: &str = "unresolved_fn";
pub const KIND_COMMENTED_CALL: &str = "commented_call";
pub const KIND_PROCEDURE_NOT_FOUND: &str = "procedure_not_found";

#[derive(Debug, Clone)]
pub struct UnmigratedItem {
    pub kind: &'static str,
    /// `pkg.proc` of the routine containing the marker.
    pub proc: String,
    /// Best-effort callee: unresolved fn name / `// CALL pkg.proc` target.
    pub callee: String,
    /// Generated file the marker was found in.
    pub file: String,
    pub line: u32,
    /// Human-readable reason + suggested remediation source.
    pub reason: String,
}

#[derive(Debug, Default, Clone)]
pub struct UnmigratedScope {
    pub counts: BTreeMap<&'static str, usize>,
    pub items: Vec<UnmigratedItem>,
}

impl UnmigratedScope {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Scan `output_dir/src/main/java` for residual markers and attribute each
/// to its procedure via `packages` (package → `{Class}Service.java`,
/// method signature → `java_method_name(proc_name)`).
pub fn scan_unmigrated_scope(output_dir: &Path, packages: &[PackageInfo]) -> UnmigratedScope {
    // service-file stem → package name
    let mut file_pkg: BTreeMap<String, String> = BTreeMap::new();
    // (pkg, java method name) → proc_name
    let mut method_proc: BTreeMap<(String, String), String> = BTreeMap::new();
    for pkg in packages {
        let class = format!("{}Service", package_to_classname(&pkg.package_name));
        file_pkg.insert(class, pkg.package_name.clone());
        for proc in &pkg.procedures {
            method_proc.insert((pkg.package_name.clone(), java_method_name(&proc.proc_name)), proc.proc_name.clone());
        }
    }

    let mut scope = UnmigratedScope::default();
    let java_root = output_dir.join("src/main/java");
    let mut stack: Vec<PathBuf> = match std::fs::read_dir(&java_root) {
        Ok(rd) => rd.filter_map(|e| e.ok()).map(|e| e.path()).collect(),
        Err(_) => return scope,
    };
    // `public <ret> <name>(` method signature tracker
    static METHOD_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^\s*public\s+(?:static\s+)?[\w<>\[\],.?]+\s+(\w+)\s*\(").unwrap()
    });
    static UNRESOLVED_FN_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"fluxgaussUnresolvedFn\(\s*"([^"]+)""#).unwrap());
    static CALL_TARGET_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"//\s*CALL\s+([A-Za-z_][\w.]*|[A-Za-z_]\w*)\s*\(").unwrap());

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
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let Some(pkg_name) = file_pkg.get(&stem) else { continue };
        let Ok(content) = std::fs::read_to_string(&path) else { continue };
        let mut cur_proc: Option<String> = None;
        for (i, line) in content.lines().enumerate() {
            if let Some(caps) = METHOD_RE.captures(line) {
                let m = caps.get(1).unwrap().as_str();
                cur_proc = method_proc.get(&(pkg_name.clone(), m.to_string())).cloned().or_else(|| {
                    // constructor / helper — keep previous proc attribution
                    cur_proc.clone()
                });
            }
            let proc_key = match &cur_proc {
                Some(p) => format!("{}.{}", pkg_name, p),
                None => format!("{}.*", pkg_name),
            };
            let push = |scope: &mut UnmigratedScope, kind: &'static str, callee: String, reason: String| {
                *scope.counts.entry(kind).or_insert(0) += 1;
                scope.items.push(UnmigratedItem {
                    kind,
                    proc: proc_key.clone(),
                    callee,
                    file: path.display().to_string(),
                    line: (i + 1) as u32,
                    reason,
                });
            };

            // fluxgaussUnresolvedFn("fn", "caller", line) — call sites only
            // (the `private static <T> T fluxgaussUnresolvedFn(String fn…`
            // definition has no quoted first arg and is skipped).
            if line.contains("fluxgaussUnresolvedFn(\"") {
                let callee = UNRESOLVED_FN_RE
                    .captures(line)
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_else(|| "-".into());
                push(
                    &mut scope,
                    KIND_UNRESOLVED_FN,
                    callee.clone(),
                    format!("unresolved function `{callee}` → fluxgaussUnresolvedFn stub（抛 UnsupportedOperationException）；建议补充 codeweb 闭包来源包或手工实现"),
                );
            }
            // Commented-out CALL — procedure not found / arity / missing callee.
            if line.contains("// CALL") {
                let callee = CALL_TARGET_RE
                    .captures(line)
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_else(|| "-".into());
                let pnf = line.contains("procedure not found");
                push(
                    &mut scope,
                    KIND_COMMENTED_CALL,
                    callee.clone(),
                    if pnf {
                        format!("跨存过调用 `{callee}` 被注释 — procedure not found in package；callee 不在已解析闭包，建议补充来源包（codeweb）或手工实现")
                    } else {
                        format!("跨存过调用 `{callee}` 被注释（arity/解析缺口）；建议核对 callee 签名并补充来源")
                    },
                );
                if pnf {
                    push(
                        &mut scope,
                        KIND_PROCEDURE_NOT_FOUND,
                        callee,
                        "procedure not found in package — callee 定义包不在 sources".into(),
                    );
                }
                continue;
            }
            if line.contains("TOBEFIX") {
                // Extract a callee-ish token when present:
                // `TOBEFIX: unresolved fn NAME(...)` / `unresolved name NAME(...)`.
                let callee = extract_tobefix_callee(line).unwrap_or_else(|| "-".into());
                push(
                    &mut scope,
                    KIND_TOBEFIX,
                    callee.clone(),
                    format!(
                        "TOBEFIX — 未解析符号 `{callee}` fail-open 降级；需人工确认并补充来源（codeweb 闭包/手工实现）"
                    ),
                );
            }
        }
    }
    scope
}

/// Best-effort callee extraction from a TOBEFIX comment line.
fn extract_tobefix_callee(line: &str) -> Option<String> {
    // `TOBEFIX: unresolved fn foo(...)` / `unresolved name foo(...)`
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"unresolved\s+(?:fn|name|ref)\s+([A-Za-z_][\w.]*)").unwrap());
    RE.captures(line).and_then(|c| c.get(1)).map(|m| m.as_str().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_service(dir: &Path, pkg: &str, body: &str) {
        let d = dir.join("src/main/java/com/x").join(pkg);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(format!("{}Service.java", package_to_classname(pkg))), body).unwrap();
    }

    #[test]
    fn scan_attributes_markers_to_proc() {
        let dir = std::env::temp_dir().join(format!("fg_unmig_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_service(
            &dir,
            "pkg_a",
            r#"package com.x.pkg_a;
public class PkgAService {
    public void doThing() {
        Object x = /* TOBEFIX: unresolved fn foo_bar(null) - pkg=? */ fluxgaussUnresolvedFn("foo_bar", "doThing", 3);
        // CALL pkg_b.other(1) — procedure not found in package
        // CALL pkg_b.arity(1,2)
    }
    private static <T> T fluxgaussUnresolvedFn(String fn, String caller, int line) { return null; }
}
"#,
        );
        let mut proc = crate::types::ProcedureInfo::new("pkg_a.do_thing".into(), "pkg_a".into(), "do_thing".into());
        proc.source_file = "pkg_a.sql".into();
        let pkg = PackageInfo {
            package_name: "pkg_a".into(),
            procedures: vec![proc],
            table_refs: Default::default(),
            package_vars: Default::default(),
            externally_shared_vars: Default::default(),
            source_file: "pkg_a.sql".into(),
            source_files: vec![],
            comments: vec![],
            java_package: "com.x.pkg_a".into(),
            custom_types: Default::default(),
            extra_mapper_methods: vec![],
            excluded_procedures: vec![],
        };
        let scope = scan_unmigrated_scope(&dir, &[pkg]);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(scope.counts.get(KIND_TOBEFIX), Some(&1));
        assert_eq!(scope.counts.get(KIND_UNRESOLVED_FN), Some(&1));
        assert_eq!(scope.counts.get(KIND_COMMENTED_CALL), Some(&2));
        assert_eq!(scope.counts.get(KIND_PROCEDURE_NOT_FOUND), Some(&1));
        assert!(scope.items.iter().all(|i| i.proc == "pkg_a.do_thing"));
        assert!(scope.items.iter().any(|i| i.callee == "foo_bar"));
        assert!(scope.items.iter().any(|i| i.callee == "pkg_b.other"));
    }
}
