#!/usr/bin/env bash
# test_dual_engine_diff.sh — exit-code contract tests for dual_engine_diff.sh
# (Issue #144 R1-R4, PR #145 review gh_comment 4731279926).
#
# Asserts, using stub engines:
#   1. identical outputs from both engines            -> exit 0
#   2. rust engine exits non-zero (ENGINE_FAIL)       -> exit non-zero
#   3. rust engine emits empty output (file_set miss) -> exit non-zero
#   4. content divergence                             -> exit non-zero
#
# Usage: scripts/test_dual_engine_diff.sh
set -u

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIFF_SH="$REPO_ROOT/scripts/dual_engine_diff.sh"
FIXTURE="$REPO_ROOT/tests/regress/fixtures/issue_144_compareto_num.sql"
WORK="$(mktemp -d /tmp/dual_diff_test.XXXXXX)"
trap 'rm -rf "$WORK"' EXIT

PASS=0; FAIL=0
ok()   { PASS=$((PASS+1)); echo "  ok   - $1"; }
bad()  { FAIL=$((FAIL+1)); echo "  FAIL - $1"; }

# Stub "python": ignores CONVERTER/args, writes one java file into the
# output_dir parsed from the -c yaml.
cat > "$WORK/py_ok.sh" <<'STUB'
#!/usr/bin/env bash
out=""
while [ $# -gt 0 ]; do
  case "$1" in -c) cfg="$2"; shift 2;; *) shift;; esac
done
out="$(grep '^output_dir:' "$cfg" | awk '{print $2}')"
mkdir -p "$out/src/main/java/com/example/demo"
printf 'class Same {}\n' > "$out/src/main/java/com/example/demo/Same.java"
exit 0
STUB

# Stub "rust": -o <dir> arg style; emits the same file (identical case) or
# nothing (empty case) depending on $STUB_MODE.
cat > "$WORK/ru_ok.sh" <<'STUB'
#!/usr/bin/env bash
out=""
while [ $# -gt 0 ]; do
  case "$1" in -o) out="$2"; shift 2;; *) shift;; esac
done
mkdir -p "$out"
if [ "${STUB_MODE:-same}" = "same" ]; then
  mkdir -p "$out/src/main/java/com/example/demo"
  printf 'class Same {}\n' > "$out/src/main/java/com/example/demo/Same.java"
fi
exit 0
STUB

cat > "$WORK/ru_fail.sh" <<'STUB'
#!/usr/bin/env bash
exit 1
STUB

# Stub "rust" emitting different content (content_diff case).
cat > "$WORK/ru_diff.sh" <<'STUB'
#!/usr/bin/env bash
out=""
while [ $# -gt 0 ]; do
  case "$1" in -o) out="$2"; shift 2;; *) shift;; esac
done
mkdir -p "$out/src/main/java/com/example/demo"
printf 'class Different {}\n' > "$out/src/main/java/com/example/demo/Same.java"
exit 0
STUB

chmod +x "$WORK"/*.sh

run_case() {
    # $1 = label, $2 = expected exit (0 or "nonzero"), rest = env assignments
    local label="$1" expect="$2"; shift 2
    env "$@" bash "$DIFF_SH" "$FIXTURE" > "$WORK/$label.log" 2>&1
    local rc=$?
    if [ "$expect" = "0" ]; then
        [ $rc -eq 0 ] && ok "$label (exit 0)" || bad "$label expected exit 0, got $rc"
    else
        [ $rc -ne 0 ] && ok "$label (exit $rc)" || bad "$label expected non-zero, got 0"
    fi
}

PY_STUB="PYTHON_BIN=$WORK/py_ok.sh"
# Strict-mode cases pin DUAL_DIFF_BASELINE to a missing file so the repo
# baseline (.dual-diff-baseline, issue #183) cannot relax them.
NO_BASELINE="DUAL_DIFF_BASELINE=$WORK/no_such_baseline"

echo "dual_engine_diff exit-code contract:"
run_case identical 0 \
    "$PY_STUB" "RUST_BIN=$WORK/ru_ok.sh" "STUB_MODE=same"
run_case engine_fail nonzero \
    "$PY_STUB" "RUST_BIN=$WORK/ru_fail.sh"
run_case file_set_miss nonzero \
    "$PY_STUB" "RUST_BIN=$WORK/ru_ok.sh" "STUB_MODE=empty"
run_case content_diff nonzero \
    "$PY_STUB" "RUST_BIN=$WORK/ru_diff.sh" "$NO_BASELINE"
# DUAL_DIFF_MAX_LINES budgets content divergence only — never engine/file-set.
run_case budget_content_ok 0 \
    "$PY_STUB" "RUST_BIN=$WORK/ru_diff.sh" "DUAL_DIFF_MAX_LINES=1000"
run_case budget_still_fails_engine nonzero \
    "$PY_STUB" "RUST_BIN=$WORK/ru_fail.sh" "DUAL_DIFF_MAX_LINES=1000"
run_case budget_still_fails_fileset nonzero \
    "$PY_STUB" "RUST_BIN=$WORK/ru_ok.sh" "STUB_MODE=empty" "DUAL_DIFF_MAX_LINES=1000"
# issue #183：基线文件机制 —— env 缺省时读 DUAL_DIFF_BASELINE；
# 文件缺失回退严格模式（diff_lines 必须为 0）；空文件/仅注释 → exit 2。
printf '1000\n' > "$WORK/baseline_ok"
printf '# only comments\n\n' > "$WORK/baseline_empty"
run_case baseline_file_budget_ok 0 \
    "$PY_STUB" "RUST_BIN=$WORK/ru_diff.sh" "DUAL_DIFF_BASELINE=$WORK/baseline_ok"
run_case baseline_file_missing_strict nonzero \
    "$PY_STUB" "RUST_BIN=$WORK/ru_diff.sh" "$NO_BASELINE"
run_case baseline_file_empty nonzero \
    "$PY_STUB" "RUST_BIN=$WORK/ru_diff.sh" "DUAL_DIFF_BASELINE=$WORK/baseline_empty"

echo ""
echo "passed=$PASS failed=$FAIL"
[ $FAIL -eq 0 ]
