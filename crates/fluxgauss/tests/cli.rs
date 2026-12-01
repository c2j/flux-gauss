use std::fs;
use std::process::Command;

/// Regression for #93/#74: CLI `-o <dir>` must be respected — generated
/// Java/XML/pom must land in `-o`, not in CWD's default `./dest`.
#[test]
fn cli_output_dir_is_respected() {
    let bin = env!("CARGO_BIN_EXE_fluxgauss");
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();

    let sql_path = cwd.join("a.sql");
    fs::write(
        &sql_path,
        "CREATE OR REPLACE FUNCTION BIGFUND.FNC_A (p_i_x VARCHAR2)\n\
         \x20 RETURN VARCHAR2 IS\n\
         BEGIN\n\
         \x20 RETURN p_i_x || '_A';\n\
         END;\n\
         /\n",
    )
    .unwrap();

    let out = cwd.join("out_ru");
    let status = Command::new(bin)
        .args(["-o", out.to_str().unwrap(), "-s", sql_path.to_str().unwrap(), "--full", "--skip-validate"])
        .current_dir(cwd)
        .status()
        .unwrap();
    assert!(status.success(), "fluxgauss CLI should exit 0");

    assert!(out.join("pom.xml").exists(), "-o dir must contain pom.xml (got output written elsewhere)");
    let mut java_files = 0;
    let src = out.join("src");
    if src.exists() {
        for entry in walk_java(&src) {
            if entry.extension().is_some_and(|e| e == "java") {
                java_files += 1;
            }
        }
    }
    assert!(java_files >= 1, "-o dir must contain generated .java sources");

    let cwd_dest = cwd.join("dest");
    assert!(!cwd_dest.exists(), "generated files must NOT land in CWD/dest when -o is given");
}

fn walk_java(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![];
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk_java(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

/// Issue #153: critical unresolved calls (callee in a registered package
/// but missing) must hard-fail the conversion by default — exit 1 with the
/// graded list printed — and pass only with `--allow-unresolved`.
fn write_missing_callee_sql(cwd: &std::path::Path) -> std::path::PathBuf {
    let sql_path = cwd.join("missing_callee.sql");
    fs::write(
        &sql_path,
        "CREATE OR REPLACE PROCEDURE PKG_A.DO_IT() IS\n\
         \x20BEGIN\n\
         \x20    CALL do_missing();\n\
         \x20END;\n\
         /\n",
    )
    .unwrap();
    sql_path
}

#[test]
fn critical_unresolved_fails_by_default_153() {
    let bin = env!("CARGO_BIN_EXE_fluxgauss");
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let sql_path = write_missing_callee_sql(cwd);
    let out = cwd.join("out_fail");

    let output = Command::new(bin)
        .args(["-o", out.to_str().unwrap(), "-s", sql_path.to_str().unwrap(), "--full", "--skip-validate"])
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(!output.status.success(), "critical unresolved must exit non-zero by default");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("未解析关键调用"), "must print the critical list:\n{}", stdout);
    // Artifacts + report are still produced before the failure exit.
    assert!(out.join("pom.xml").exists(), "artifacts should still be generated");
}

#[test]
fn critical_unresolved_allowed_with_flag_153() {
    let bin = env!("CARGO_BIN_EXE_fluxgauss");
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let sql_path = write_missing_callee_sql(cwd);
    let out = cwd.join("out_allow");

    let output = Command::new(bin)
        .args([
            "-o",
            out.to_str().unwrap(),
            "-s",
            sql_path.to_str().unwrap(),
            "--full",
            "--skip-validate",
            "--allow-unresolved",
        ])
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "--allow-unresolved must let the conversion pass: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--allow-unresolved"), "flag acknowledgement must be printed:\n{}", stdout);
}

/// Regression for #147: a DG-only config (dependency_graph enabled with
/// effective seeds, no `sources`) must NOT be rejected with
/// "No source files resolved" — sources come from the codeweb closure.
/// The run may still fail later (empty closure here), but the emptiness
/// rejection must be deferred.
#[test]
fn dg_only_config_passes_source_validation() {
    let bin = env!("CARGO_BIN_EXE_fluxgauss");
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let project = cwd.join("corpus");
    std::fs::create_dir_all(&project).unwrap();
    let cfg = cwd.join("dg_only.yaml");
    std::fs::write(
        &cfg,
        format!(
            "output_dir: {}\nbase_package: com.example.dg\nprocedure_filter:\n  - pkg_x.proc_y\ndependency_graph:\n  enabled: true\n  project: {}\n  seeds:\n    - pkg_x.proc_y\n  refresh: never\n",
            cwd.join("out").display(),
            project.display()
        ),
    )
    .unwrap();

    let out = Command::new(bin).args(["-c", cfg.to_str().unwrap(), "--full"]).current_dir(cwd).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("No source files resolved"),
        "#147: DG-only config must not be rejected at source validation (stderr: {})",
        stderr
    );
}
