//! Issue #153 r3: post-generation scan of `src/test/java` for the
//! *effective oracle* metric — an assertion only counts when it can
//! actually turn the build red: the method must be enabled (no
//! `@Disabled`) and the assertion must not sit behind an `assumeTrue`
//! gate (assumption-abort ⇒ skipped, not failed). Infra guards
//! (`FIXTURE_SCHEMA_DRIFT`, `IT_RUNTIME_GAP`) are environment skip
//! hatches, not assertion gates, and do not gate oracle counting.
//!
//! Also produces the static skipped distribution (assumption-gated
//! methods, `@Disabled` by reason class) and per-method gate records
//! used for the per-seed IT status table.

use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct OracleStats {
    /// `@Test` methods without `@Disabled`.
    pub enabled_methods: usize,
    /// Enabled methods containing ≥1 unguarded assertion/verify.
    pub methods_with_unguarded: usize,
    /// Assertion call sites reachable without passing an assumeTrue gate.
    pub unguarded_asserts: usize,
    /// Assertion call sites positioned after a gating assumeTrue.
    pub gated_asserts: usize,
    /// `verify(..., atLeast(0))` sites — vacuous, can never fail.
    pub vacuous_verifies: usize,
}

#[derive(Debug, Clone)]
pub struct TestMethodGate {
    pub class_name: String,
    pub method: String,
    pub is_itest: bool,
    /// `@Disabled("...")` reason; None when the method is enabled.
    pub disabled_reason: Option<String>,
    pub unguarded_asserts: usize,
    pub gated_asserts: usize,
    /// Non-infra `assumeTrue`/`assumeFalse` call sites in the body.
    pub gating_assumes: usize,
    /// `verify(..., atLeast(0))` sites — vacuous, can never fail.
    pub vacuous_verifies: usize,
}

#[derive(Debug, Clone, Default)]
pub struct TestOracleScan {
    pub unit: OracleStats,
    pub itest: OracleStats,
    pub methods: Vec<TestMethodGate>,
}

/// Issue #153 r6-3: executed-oracle stats parsed from surefire/failsafe
/// JUnit XML reports (`target/{surefire,failsafe}-reports/TEST-*.xml`) —
/// the *dynamic* counterpart of the static scan: what actually ran, was
/// skipped, failed or errored in the last `mvn test`/`mvn verify`.
#[derive(Debug, Clone, Default)]
pub struct ExecutedSuiteStats {
    /// "unit" (surefire) or "itest" (failsafe / `-Pintegration`).
    pub suite: String,
    pub report_files: usize,
    pub tests: usize,
    pub skipped: usize,
    pub failures: usize,
    pub errors: usize,
    /// Testcase-level detail for the static-oracle join: (class, method,
    /// ran, failed). `ran` = executed and not skipped.
    pub cases: Vec<(String, String, bool, bool)>,
    /// r6-3 executed oracle: ran methods carrying ≥1 unguarded assertion
    /// per the static scan (filled by `join_static_oracle`).
    pub unguarded_ran: usize,
}

#[derive(Debug, Clone, Default)]
pub struct ExecutedOracleScan {
    pub unit: ExecutedSuiteStats,
    pub itest: ExecutedSuiteStats,
    /// Total TEST-*.xml files found across both report dirs.
    pub report_files: usize,
}

impl ExecutedOracleScan {
    /// Join executed testcases with the static oracle scan: a ran
    /// (non-skipped) method counts toward `unguarded_ran` when the static
    /// scan sees ≥1 unguarded assertion in the same class+method.
    pub fn join_static_oracle(&mut self, static_scan: &TestOracleScan) {
        for stats in [&mut self.unit, &mut self.itest] {
            stats.unguarded_ran = stats
                .cases
                .iter()
                .filter(|(cls, m, ran, _failed)| {
                    *ran && static_scan
                        .methods
                        .iter()
                        .any(|g| g.class_name == *cls && g.method == *m && g.unguarded_asserts > 0)
                })
                .count();
        }
    }

    /// executed-oracle rate per suite: ran methods with unguarded asserts
    /// / all ran methods. None when nothing ran.
    pub fn executed_oracle_rate(&self, itest: bool) -> Option<f64> {
        let s = if itest { &self.itest } else { &self.unit };
        let ran = s.cases.iter().filter(|c| c.2).count();
        if ran == 0 {
            return None;
        }
        Some(100.0 * s.unguarded_ran as f64 / ran as f64)
    }
}

/// Scan `<output_dir>/target/{surefire,failsafe}-reports/TEST-*.xml`.
/// Reports are from the *previous* Maven run (generation happens before
/// `mvn test`/`verify`), so this is a best-effort "last executed"口径 —
/// absent reports yield an empty scan, not an error.
pub fn scan_executed_reports(output_dir: &str) -> ExecutedOracleScan {
    let mut scan = ExecutedOracleScan::default();
    let target = Path::new(output_dir).join("target");
    // Both report dirs are scanned, but the suite is classified per FILE by
    // the testsuite class name (`*IntegrationTest` → itest) — generated
    // projects run ITs under surefire, so the directory alone is not a
    // reliable discriminator.
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    for dir_name in ["surefire-reports", "failsafe-reports"] {
        let dir = target.join(dir_name);
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        files.extend(rd.flatten().map(|e| e.path()).filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("TEST-") && n.to_string_lossy().ends_with(".xml"))
        }));
    }
    files.sort();
    for f in files {
        {
            let Ok(content) = std::fs::read_to_string(&f) else { continue };
            // `<testsuite ... tests="N" skipped="N" failures="N" errors="N" ...>`
            // — attrs may appear in any order on the root tag.
            let Some(tag) = content.find("<testsuite") else { continue };
            let tag_end = content[tag..].find('>').map(|e| tag + e).unwrap_or(content.len());
            let tag_text = &content[tag..tag_end];
            static ATTR_RE: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| regex::Regex::new(r#"\b(\w+)="(\d+)""#).unwrap());
            let get = |name: &str| -> usize {
                ATTR_RE.captures_iter(tag_text).find(|c| &c[1] == name).and_then(|c| c[2].parse().ok()).unwrap_or(0)
            };
            // testsuite name = FQN of the test class → simple name for the
            // static-scan join (file stem).
            static SUITE_NAME_RE: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| regex::Regex::new(r#"\bname="([^"]+)""#).unwrap());
            let class_name = SUITE_NAME_RE
                .captures(tag_text)
                .map(|c| c[1].rsplit('.').next().unwrap_or(&c[1]).to_string())
                .unwrap_or_default();
            let is_itest = class_name.ends_with("IntegrationTest");
            let stats = if is_itest { &mut scan.itest } else { &mut scan.unit };
            stats.suite = if is_itest { "itest".into() } else { "unit".into() };
            stats.report_files += 1;
            stats.tests += get("tests");
            stats.skipped += get("skipped");
            stats.failures += get("failures");
            stats.errors += get("errors");
            // Per-testcase detail: `<testcase name="m" ...>...</testcase>`
            // or self-closing `<testcase name="m" .../>`. A `<skipped/>`
            // child means assumption-abort/@Disabled; `<failure>`/`<error>`
            // children mean it ran and went red.
            static CASE_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r#"(?s)<testcase\b([^>]*?)(?:/>|>(.*?)</testcase>)"#).unwrap()
            });
            static NAME_RE: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| regex::Regex::new(r#"\bname="([^"]+)""#).unwrap());
            for cap in CASE_RE.captures_iter(&content) {
                let attrs = &cap[1];
                let Some(nm) = NAME_RE.captures(attrs) else { continue };
                let method = nm[1].to_string();
                let body = cap.get(2).map(|m| m.as_str()).unwrap_or("");
                let skipped = body.contains("<skipped");
                let failed = body.contains("<failure") || body.contains("<error");
                stats.cases.push((class_name.clone(), method, !skipped, failed));
            }
        }
    }
    scan.report_files = scan.unit.report_files + scan.itest.report_files;
    scan
}

/// `@Disabled` reason → skipped-distribution bucket (#153 r3).
pub fn disabled_bucket(reason: &str) -> &'static str {
    if reason.contains("cannot terminate while loop") {
        "disabled_while_loop"
    } else if reason.contains("unresolved PL/pgSQL function stub") {
        "disabled_unresolved_stub"
    } else if reason.contains("NOT MIGRATED") {
        "not_migrated"
    } else if reason.contains("FUNCTION_DEPLOYMENT_GAP") || reason.contains("DETERMINISTIC_SOURCE_SEMANTICS") {
        "function_deployment_gap"
    } else if reason.contains("no effective assertion")
        || reason.contains("cannot exercise runtime-constructed dynamic SQL")
        || reason.contains("Converter stub")
    {
        "disabled_fail_closed"
    } else {
        "disabled_other"
    }
}

/// Gate reason → unblock condition shown in the report (#153 r3-B).
pub fn unblock_condition(reason: &str) -> &'static str {
    if reason.contains("cannot terminate while loop") {
        "需证明循环可终止（fixture 收敛）或人工编写 IT"
    } else if reason.contains("unresolved PL/pgSQL function stub") {
        "待未解析函数 callee 补齐（#151/#149）或人工实现 stub 后恢复"
    } else if reason.contains("cannot exercise runtime-constructed dynamic SQL") {
        "动态 SQL 依赖运行时表名/片段，需 #148 域级断言或人工 IT"
    } else if reason.contains("NOT MIGRATED") {
        "待 callee 迁移补齐或人工实现业务体后恢复 IT（no-op/注释调用不计为已迁移）"
    } else if reason.contains("FUNCTION_DEPLOYMENT_GAP") || reason.contains("DETERMINISTIC_SOURCE_SEMANTICS") {
        "待 SQL 函数 DDL / 外部包常量引用可部署（openGauss 方言转换/手工部署 db/functions.sql）后恢复 IT"
    } else if reason.contains("no effective assertion") {
        "需 #148 域级断言设计（返回值/边界数据）"
    } else if reason.contains("Converter stub") {
        "复杂 PL/pgSQL 模式需人工实现后恢复 IT"
    } else {
        "人工审查门控原因后决定是否恢复"
    }
}

/// Scan every `*.java` under `<output_dir>/src/test/java`.
pub fn scan_test_oracle(output_dir: &str) -> TestOracleScan {
    let mut scan = TestOracleScan::default();
    let root = Path::new(output_dir).join("src/test/java");
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    collect_java_files(&root, &mut files);
    files.sort();
    for f in files {
        let is_itest = f.to_string_lossy().contains("/itest/");
        let Ok(content) = std::fs::read_to_string(&f) else { continue };
        let class_name = f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        for m in scan_file_methods(&content, &class_name, is_itest) {
            let stats = if m.is_itest { &mut scan.itest } else { &mut scan.unit };
            if m.disabled_reason.is_none() {
                stats.enabled_methods += 1;
                if m.unguarded_asserts > 0 {
                    stats.methods_with_unguarded += 1;
                }
                // Disabled methods can never run — their asserts are not
                // oracle signal and must not inflate the totals.
                stats.unguarded_asserts += m.unguarded_asserts;
                stats.gated_asserts += m.gated_asserts;
                stats.vacuous_verifies += m.vacuous_verifies;
            }
            scan.methods.push(m);
        }
    }
    scan
}

fn collect_java_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_java_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "java") {
            out.push(p);
        }
    }
}

/// Blank out string/char literals and line comments, preserving byte
/// length so regex offsets stay valid against the original text.
fn mask_java_noise(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = src.as_bytes().to_vec();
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
            }
            _ => i += 1,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Extract `{...}` body starting at the first `{` at/after `from`.
/// Byte offsets stay valid because `mask_java_noise` preserves length.
fn body_at(src: &str, from: usize) -> Option<String> {
    let masked = mask_java_noise(src);
    let mb = masked.as_bytes();
    let mut i = from;
    while i < mb.len() && mb[i] != b'{' {
        i += 1;
    }
    if i >= mb.len() {
        return None;
    }
    let mut depth = 0i32;
    let mut j = i;
    while j < mb.len() {
        match mb[j] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(src[i..=j].to_string());
                }
            }
            _ => {}
        }
        j += 1;
    }
    None
}

fn scan_file_methods(content: &str, class_name: &str, is_itest: bool) -> Vec<TestMethodGate> {
    let masked = mask_java_noise(content);
    let test_re = regex::Regex::new(r"(?m)^[ \t]*@Test\b").unwrap();
    let void_re = regex::Regex::new(r"void\s+(\w+)\s*\(").unwrap();
    let assert_re = regex::Regex::new(r"\b(assert\w*|fail|verify)\s*\(").unwrap();
    let assume_re = regex::Regex::new(r"\bassume\w*\s*\(").unwrap();
    let disabled_kw = regex::Regex::new(r"Disabled\s*\(").unwrap();
    let disabled_reason_re = regex::Regex::new(r#"Disabled\s*\(\s*"((?:[^"\\]|\\.)*)"\s*\)"#).unwrap();

    let mut out = Vec::new();
    for tm in test_re.find_iter(&masked) {
        // Method signature + body: scan forward for `void name(` then `{`.
        let window_end = (tm.start() + 800).min(masked.len());
        let window = &masked[tm.start()..window_end];
        let Some(vm) = void_re.captures(window) else { continue };
        let name = vm[1].to_string();
        let sig_end = tm.start() + vm.get(0).unwrap().end();
        let Some(body) = body_at(content, sig_end) else { continue };

        // @Disabled: belongs to the *next* @Test, so bound the search to
        // the region after the previous member (`}` or prior `@Test`) —
        // a wider window would leak the previous method's annotation.
        // The keyword is located on masked text (strings blanked) but the
        // reason literal is recovered from the original source at the
        // same byte offset.
        let head = &masked[..tm.start()];
        let mut region_start = tm.start().saturating_sub(400);
        if let Some(p) = head.rfind('}') {
            region_start = region_start.max(p + 1);
        }
        if let Some(p) = head.rfind("@Test") {
            region_start = region_start.max(p);
        }
        let disabled_reason = disabled_kw.find_iter(&masked[region_start..tm.start()]).last().and_then(|km| {
            let abs = region_start + km.start();
            disabled_reason_re.captures(&content[abs..]).map(|c| c[1].replace("\\\"", "\"").replace("\\n", "\n"))
        });

        let body_masked = mask_java_noise(&body);
        // Gating assumes: non-infra assumeTrue/assumeFalse sites.
        let mut gate_offsets: Vec<usize> = Vec::new();
        let mut gating_assumes = 0usize;
        for am in assume_re.find_iter(&body_masked) {
            // Statement text (original) up to the next ';' — classify infra.
            let stmt_end = body[am.start()..].find(';').map(|d| (am.start() + d).min(body.len())).unwrap_or(body.len());
            let stmt = &body[am.start()..stmt_end];
            let infra = stmt.contains("FIXTURE_SCHEMA_DRIFT") || stmt.contains("IT_RUNTIME_GAP");
            if infra {
                continue;
            }
            gating_assumes += 1;
            gate_offsets.push(am.start());
        }
        gate_offsets.sort_unstable();
        let first_gate = gate_offsets.first().copied();

        let mut unguarded = 0usize;
        let mut gated = 0usize;
        let mut vacuous = 0usize;
        for cap in assert_re.captures_iter(&body_masked) {
            let m = cap.get(0).unwrap();
            let kind = cap.get(1).unwrap().as_str();
            // verify(..., atLeast(0)) can never fail — vacuous oracle.
            if kind == "verify" {
                let tail_end = (m.end() + 400).min(body.len());
                let tail = &body[m.end()..tail_end];
                let semi = tail.find(';').unwrap_or(tail.len());
                if tail[..semi].contains("atLeast(0)") {
                    vacuous += 1;
                    continue;
                }
            }
            if first_gate.is_some_and(|g| m.start() >= g) {
                gated += 1;
            } else {
                unguarded += 1;
            }
        }

        out.push(TestMethodGate {
            class_name: class_name.to_string(),
            method: name,
            is_itest,
            disabled_reason,
            unguarded_asserts: unguarded,
            gated_asserts: gated,
            gating_assumes,
            vacuous_verifies: vacuous,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_test(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
    }

    #[test]
    fn test_oracle_scan_unit_and_itest() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().to_string_lossy().into_owned();
        write_test(
            dir.path(),
            "src/test/java/com/x/service/FooServiceTest.java",
            r#"package com.x.service;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Disabled;
import static org.junit.jupiter.api.Assertions.*;
import static org.mockito.Mockito.*;
class FooServiceTest {
    @Test
    void testPlain() {
        assertEquals(1, 2);
    }
    @Disabled("no effective assertion")
    @Test
    void testDisabled() {
        assertTrue(true);
    }
    @Test
    void testGated() {
        assumeTrue(false, "drift");
        assertEquals(1, 1);
        verify(svc).call(any(), any());
    }
    @Test
    void testVacuous() {
        verify(svc, atLeast(0)).call(any());
        assertNotNull(x);
    }
}
"#,
        );
        write_test(
            dir.path(),
            "src/test/java/com/x/itest/FooIntegrationTest.java",
            r#"package com.x.itest;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Disabled;
import static org.junit.jupiter.api.Assertions.*;
import static org.junit.jupiter.api.Assumptions.*;
class FooIntegrationTest {
    @Test
    void testInfraGuard() {
        assumeTrue("FIXTURE_SCHEMA_DRIFT: missing column", false);
        assertEquals(1, 1);
    }
    @Disabled("unresolved PL/pgSQL function stub reached")
    @Test
    void testStubDisabled() {
        assertEquals(1, 1);
    }
}
"#,
        );
        let scan = scan_test_oracle(&out);

        // unit: 3 enabled (testPlain/testGated/testVacuous), 1 disabled
        assert_eq!(scan.unit.enabled_methods, 3);
        // testGated's asserts sit behind assumeTrue → only testPlain and
        // testVacuous carry unguarded oracles.
        assert_eq!(scan.unit.methods_with_unguarded, 2);
        // unguarded: testPlain 1 + testVacuous assertNotNull 1 = 2
        //   (testGated's assert is after assumeTrue; vacuous verify excluded)
        assert_eq!(scan.unit.unguarded_asserts, 2);
        assert_eq!(scan.unit.gated_asserts, 2); // testGated assertEquals + verify
        assert_eq!(scan.unit.vacuous_verifies, 1);

        // itest: 1 enabled (infra guard does NOT gate), 1 disabled
        assert_eq!(scan.itest.enabled_methods, 1);
        assert_eq!(scan.itest.methods_with_unguarded, 1);
        assert_eq!(scan.itest.unguarded_asserts, 1);
        assert_eq!(scan.itest.gated_asserts, 0);

        let gated = scan.methods.iter().find(|m| m.method == "testGated").unwrap();
        assert_eq!(gated.gating_assumes, 1);
        assert_eq!(gated.unguarded_asserts, 0);
        assert_eq!(gated.gated_asserts, 2);

        let infra = scan.methods.iter().find(|m| m.method == "testInfraGuard").unwrap();
        assert_eq!(infra.gating_assumes, 0, "infra assumeTrue must not gate oracle");
        assert_eq!(infra.unguarded_asserts, 1);

        let dis = scan.methods.iter().find(|m| m.method == "testStubDisabled").unwrap();
        assert!(dis.disabled_reason.as_deref().unwrap().contains("unresolved"));
        assert_eq!(disabled_bucket(dis.disabled_reason.as_deref().unwrap()), "disabled_unresolved_stub");
    }

    #[test]
    fn test_disabled_bucket_and_unblock() {
        assert_eq!(disabled_bucket("cannot terminate while loop"), "disabled_while_loop");
        assert_eq!(disabled_bucket("unresolved PL/pgSQL function stub reached"), "disabled_unresolved_stub");
        assert_eq!(disabled_bucket("no effective assertion generated"), "disabled_fail_closed");
        assert_eq!(disabled_bucket("cannot exercise runtime-constructed dynamic SQL"), "disabled_fail_closed");
        assert_eq!(disabled_bucket("NOT MIGRATED — no executable business effect"), "not_migrated");
        assert_eq!(disabled_bucket("something else"), "disabled_other");
        assert!(unblock_condition("unresolved PL/pgSQL function stub").contains("未解析"));
        assert!(unblock_condition("NOT MIGRATED — x").contains("callee"));
    }

    /// Issue #153 r6-3: executed-oracle scan aggregates surefire (unit)
    /// and failsafe (IT) TEST-*.xml reports; missing dirs → empty scan.
    #[test]
    fn test_executed_reports_scan() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().to_string_lossy().into_owned();
        // No reports yet → empty scan, no panic.
        let scan = scan_executed_reports(&out);
        assert_eq!(scan.report_files, 0);

        let surefire = dir.path().join("target/surefire-reports");
        let failsafe = dir.path().join("target/failsafe-reports");
        std::fs::create_dir_all(&surefire).unwrap();
        std::fs::create_dir_all(&failsafe).unwrap();
        std::fs::write(
            surefire.join("TEST-com.x.FooServiceTest.xml"),
            r#"<?xml version="1.0"?><testsuite name="FooServiceTest" tests="10" skipped="4" failures="0" errors="0" time="1.0"><testcase name="a"/></testsuite>"#,
        )
        .unwrap();
        std::fs::write(
            surefire.join("TEST-com.x.BarServiceTest.xml"),
            r#"<?xml version="1.0"?><testsuite name="BarServiceTest" tests="5" skipped="1" failures="1" errors="0" time="1.0"><testcase name="b"/></testsuite>"#,
        )
        .unwrap();
        // Generated projects run ITs under surefire too — suite
        // classification is by testsuite class name, not report dir.
        std::fs::write(
            surefire.join("TEST-com.x.itest.FooIntegrationTest.xml"),
            r#"<?xml version="1.0"?><testsuite name="FooIntegrationTest" tests="20" skipped="15" failures="0" errors="1" time="2.0"><testcase name="c"/></testsuite>"#,
        )
        .unwrap();
        let _ = failsafe;
        // Non-TEST files are ignored.
        std::fs::write(surefire.join("com.x.FooServiceTest.txt"), "junk").unwrap();

        let scan = scan_executed_reports(&out);
        assert_eq!(scan.report_files, 3);
        assert_eq!(scan.unit.report_files, 2);
        assert_eq!(scan.unit.tests, 15);
        assert_eq!(scan.unit.skipped, 5);
        assert_eq!(scan.unit.failures, 1);
        assert_eq!(scan.unit.errors, 0);
        assert_eq!(scan.itest.report_files, 1);
        assert_eq!(scan.itest.tests, 20);
        assert_eq!(scan.itest.skipped, 15);
        assert_eq!(scan.itest.errors, 1);

        // Testcase join: unit suite ran `a` (FooServiceTest) and `b`
        // (BarServiceTest); static oracle marks `a` as having an
        // unguarded assert → executed oracle = 1/2 = 50%.
        let mut static_scan = TestOracleScan::default();
        static_scan.methods.push(TestMethodGate {
            class_name: "FooServiceTest".into(),
            method: "a".into(),
            is_itest: false,
            disabled_reason: None,
            unguarded_asserts: 1,
            gated_asserts: 0,
            gating_assumes: 0,
            vacuous_verifies: 0,
        });
        let mut scan = scan;
        scan.join_static_oracle(&static_scan);
        let ran = scan.unit.cases.iter().filter(|c| c.2).count();
        assert_eq!(ran, 2, "unit cases: {:?}", scan.unit.cases);
        assert_eq!(scan.unit.unguarded_ran, 1);
        let rate = scan.executed_oracle_rate(false).unwrap();
        assert!((rate - 50.0).abs() < 0.01, "rate={}", rate);
        // itest ran `c` with no static unguarded assert → 0%.
        assert_eq!(scan.executed_oracle_rate(true), Some(0.0));
    }
}
