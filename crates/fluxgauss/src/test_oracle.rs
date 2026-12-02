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

/// `@Disabled` reason → skipped-distribution bucket (#153 r3).
pub fn disabled_bucket(reason: &str) -> &'static str {
    if reason.contains("cannot terminate while loop") {
        "disabled_while_loop"
    } else if reason.contains("unresolved PL/pgSQL function stub") {
        "disabled_unresolved_stub"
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
        assert_eq!(disabled_bucket("something else"), "disabled_other");
        assert!(unblock_condition("unresolved PL/pgSQL function stub").contains("未解析"));
    }
}
