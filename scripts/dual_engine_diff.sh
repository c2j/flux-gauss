#!/usr/bin/env bash
# dual_engine_diff.sh — Python vs Rust fluxgauss engine divergence diff.
#
# For each fixture (default: tests/regress/fixtures/issue_144_*.sql), converts
# once with the Python engine and once with the Rust engine into temp dirs,
# normalizes generated sources, diffs them, and prints a per-fixture summary
# table plus divergence samples.
#
# Usage:
#   scripts/dual_engine_diff.sh [fixture.sql ...]
#   scripts/dual_engine_diff.sh --all-issue144
#
# Env overrides:
#   PYTHON_BIN   Python interpreter (default /Users/c2j/dev/miniforge3/bin/python)
#   OGSQL_BIN    ogsql binary for the Python engine (default /opt/homebrew/bin/ogsql)
#   RUST_BIN     fluxgauss binary (default: cargo run -q -p fluxgauss --)
#   KEEP=1       keep temp dirs and print their paths
#   --raw        disable normalization (diff generated sources verbatim)
#   DUAL_DIFF_MAX_LINES  optional non-negative integer: content diff_lines may
#                        exceed 0 up to this budget without failing the run
#                        (engine_fails / file_set_divs always fail). Used by
#                        CI while known P1-P3 semantic divergences remain.
#                        When unset, the budget is read from the repo baseline
#                        file .dual-diff-baseline (first non-comment line must
#                        be a non-negative integer). Baseline updates MUST be
#                        attributed in the PR (+N/-N fixture list) — issue #183.
#   DUAL_DIFF_BASELINE  optional path override for the baseline file
#                        (default: <repo>/.dual-diff-baseline).
#
# Exit code: 0 = no divergence on any compared file; 1 = divergence found;
#            2 = tool/usage error.
set -u

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT" || exit 2

PYTHON_BIN="${PYTHON_BIN:-/Users/c2j/dev/miniforge3/bin/python}"
OGSQL_BIN="${OGSQL_BIN:-/opt/homebrew/bin/ogsql}"
CONVERTER="$REPO_ROOT/converter/flux_gauss.py"
FIXTURE_GLOB="tests/regress/fixtures/issue_144_*.sql"
SAMPLE_N=5

NORMALIZE=1
fixtures=()
for arg in "$@"; do
    case "$arg" in
        --all-issue144) ;;
        --raw) NORMALIZE=0 ;;
        -h|--help) sed -n '2,21p' "$0"; exit 0 ;;
        *) fixtures+=("$arg") ;;
    esac
done
if [ "${#fixtures[@]}" -eq 0 ]; then
    while IFS= read -r f; do fixtures+=("$f"); done < <(ls $FIXTURE_GLOB 2>/dev/null | sort)
fi
if [ "${#fixtures[@]}" -eq 0 ]; then
    echo "dual_engine_diff: no fixtures matched $FIXTURE_GLOB" >&2
    exit 2
fi

command -v "$PYTHON_BIN" >/dev/null 2>&1 || { echo "dual_engine_diff: python not found: $PYTHON_BIN" >&2; exit 2; }
[ -x "$OGSQL_BIN" ] || { echo "dual_engine_diff: ogsql not found: $OGSQL_BIN" >&2; exit 2; }
[ -f "$CONVERTER" ] || { echo "dual_engine_diff: converter not found: $CONVERTER" >&2; exit 2; }

# issue #183：ratchet 基线文件化。DUAL_DIFF_MAX_LINES 未显式给出时从
# 仓库基线文件读取（首个非注释行必须是非负整数）；基线更新必须在 PR 中
# 显式归因。基线文件缺失时回退为严格模式（diff_lines 必须为 0）。
BASELINE_FILE="${DUAL_DIFF_BASELINE:-$REPO_ROOT/.dual-diff-baseline}"
BUDGET_SRC=""
if [ -z "${DUAL_DIFF_MAX_LINES:-}" ] && [ -f "$BASELINE_FILE" ]; then
    DUAL_DIFF_MAX_LINES="$(grep -vE '^[[:space:]]*(#|$)' "$BASELINE_FILE" | head -1 | tr -d '[:space:]')"
    [ -n "$DUAL_DIFF_MAX_LINES" ] || {
        echo "dual_engine_diff: baseline file has no budget line: $BASELINE_FILE" >&2
        exit 2
    }
    export DUAL_DIFF_MAX_LINES
    BUDGET_SRC="$BASELINE_FILE"
fi

# Normalize generated sources for cross-engine diff (P3 装饰性降噪，
# devin-issue144-020):
#  - strip trailing whitespace; collapse path prefix ending in .sql to the
#    bare filename (Source: comments embed absolute paths on the Rust side,
#    relative on Python); drop timestamp lines
#  - drop pure comment lines (//, /*, *, <!--) — comment content/position is
#    decoration; EXCEPT `// UNREACHABLE:` which carries commented-out code
#    and therefore encodes a semantic reachability decision
#  - drop blank lines; strip leading indentation
#  - sort contiguous `import ` blocks (import order is decoration)
#  - ServiceTest mock key naming: camelCase→snake_case on first-arg quoted
#    keys of .put(/.get(/.getOrDefault(/.containsKey( in test sources only
#    (record-key naming in main sources stays visible — it is semantic)
normalize() {
    if [ "$NORMALIZE" = "0" ]; then cat "$1"; return; fi
    perl -e '
        use strict; use warnings;
        my $is_test = $ARGV[0] =~ m{/test/|Test\.java$};
        local $/;
        my $src = <>;
        # 多行块注释整体剥离（生成代码中 /* */ 与 <!-- --> 仅注释用途）
        $src =~ s{/\*.*?\*/}{}gs;
        $src =~ s/<!--.*?-->//gs;
        my @imp;
        sub flush_imp { print map { "$_\n" } sort @imp if @imp; @imp = (); }
        for my $l (split /\n/, $src, -1) {
            $l =~ s/[ \t]+$//;
            $l =~ s{(?:/[A-Za-z0-9_.-]+)*/([A-Za-z0-9_-]+\.sql)}{$1}g;
            $l =~ s/\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(\.\d+)?//g;
            next if $l =~ /^\s*$/;
            if ($l =~ m{^\s*//} && $l !~ m{//\s*UNREACHABLE:}) {
                flush_imp(); next;
            }
            $l =~ s/^\s+//;
            if ($is_test) {
                # assertNotNull 消息实参版本差异属装饰性（issue #183）：
                # py 侧生成 `assertNotNull(x)`、ru 侧生成
                # `assertNotNull(x, "...")`。统一剥掉末位字符串实参。
                $l =~ s{\bassertNotNull\((.*),\s*"(?:[^"\\]|\\.)*"\s*\)}{assertNotNull($1)}g;
                $l =~ s{(\.(?:put|get|getOrDefault|containsKey)\(\s*")([a-z][A-Za-z0-9_]*")}
                       { my ($pre, $key) = ($1, $2);
                         $key =~ s/([a-z0-9])([A-Z])/$1 . "_" . lc($2)/ge;
                         $key = lc($key);
                         $pre . $key }ge;
                # camel/snake 双键归一后同一 key 可能出现重复 put —— 按 key 去重
                # （仅字面量值，含括号的复杂值不匹配、保持原样）。
                my %seen_put;
                $l =~ s{((\w+\.)?put\("([^"]+)",\s*[^;()]*\))\s*;?}
                       { my ($call, $recv, $key) = ($1, $2 // "", $3);
                         my $dk = $recv . $key;
                         $seen_put{$dk}++ ? "" : "$call;" }ge;
            }
            # put 去重后可能残留连续空白/行尾空格 —— 统一归一
            $l =~ s/;[ \t]{2,}/; /g;
            $l =~ s/[ \t]+$//;
            if ($l =~ /^import\s/) { push @imp, $l; next; }
            flush_imp();
            print "$l\n";
        }
        flush_imp();
    ' "$1"
}

# Collect comparable generated files: everything under <out>/src.
collect_files() {
    local out="$1"
    (cd "$out" 2>/dev/null && find src -type f \( -name '*.java' -o -name '*.xml' \) | sort)
}

RUST_CMD="${RUST_BIN:-cargo run -q -p fluxgauss --}"

WORK="$(mktemp -d /tmp/dual_diff.XXXXXX)"
trap 'if [ "${KEEP:-0}" != "1" ]; then rm -rf "$WORK"; fi' EXIT

total_fixtures=0
total_diverged_files=0
total_diff_lines=0
total_engine_fails=0
total_set_divs=0
declare -a summary_rows=()

for fixture in "${fixtures[@]}"; do
    [ -f "$fixture" ] || { echo "dual_engine_diff: fixture not found: $fixture" >&2; exit 2; }
    fixture_base="$(basename "$fixture")"
    stem="${fixture_base%.sql}"
    py_out="$WORK/$stem/py"
    ru_out="$WORK/$stem/ru"
    mkdir -p "$py_out" "$ru_out"

    # Python engine: temp yaml with the single fixture as its only source.
    cat > "$WORK/$stem/py.yaml" <<EOF
output_dir: $py_out
base_package: com.example.demo
sources:
  - $REPO_ROOT/$fixture
EOF
    OGSQL_BIN="$OGSQL_BIN" "$PYTHON_BIN" "$CONVERTER" -c "$WORK/$stem/py.yaml" --full \
        > "$WORK/$stem/py.log" 2>&1
    py_rc=$?

    # Rust engine: CLI one-shot mode.
    $RUST_CMD -o "$ru_out" -s "$REPO_ROOT/$fixture" --skip-validate \
        > "$WORK/$stem/ru.log" 2>&1
    ru_rc=$?

    total_fixtures=$((total_fixtures + 1))

    if [ $py_rc -ne 0 ] || [ $ru_rc -ne 0 ]; then
        total_engine_fails=$((total_engine_fails + 1))
        summary_rows+=("$stem|ENGINE_FAIL|py_rc=$py_rc ru_rc=$ru_rc|-|-|-|")
        continue
    fi

    py_files="$(collect_files "$py_out")"
    ru_files="$(collect_files "$ru_out")"

    # File-set divergence: missing / extra.
    missing_py="$(comm -23 <(echo "$ru_files") <(echo "$py_files") | tr '\n' ' ')"
    missing_ru="$(comm -13 <(echo "$ru_files") <(echo "$py_files") | tr '\n' ' ')"
    set_div=0
    [ -n "$missing_py" ] && set_div=1
    [ -n "$missing_ru" ] && set_div=1
    [ $set_div -eq 1 ] && total_set_divs=$((total_set_divs + 1))

    fixture_diff_lines=0
    fixture_div_files=0
    samples=""
    for f in $(echo "$py_files" "$ru_files" | tr ' ' '\n' | sort -u); do
        [ -f "$py_out/$f" ] && [ -f "$ru_out/$f" ] || continue
        normalize "$py_out/$f" > "$WORK/py.norm"
        normalize "$ru_out/$f" > "$WORK/ru.norm"
        if ! diff -q "$WORK/py.norm" "$WORK/ru.norm" >/dev/null; then
            n=$(diff "$WORK/py.norm" "$WORK/ru.norm" | grep -c '^[<>]')
            fixture_diff_lines=$((fixture_diff_lines + n))
            fixture_div_files=$((fixture_div_files + 1))
            total_diverged_files=$((total_diverged_files + 1))
            samples="yes"
            {
                echo "  [$f]"
                diff "$WORK/py.norm" "$WORK/ru.norm" | grep '^[<>]' | head -$SAMPLE_N \
                    | cut -c1-200 | sed 's/^/    /'
            } >> "$WORK/$stem.samples"
        fi
    done
    total_diff_lines=$((total_diff_lines + fixture_diff_lines))

    # 粗分类：missing/extra 文件优先，其次内容分歧。
    if [ $set_div -eq 1 ]; then
        cat_label="file_set"
    elif [ $fixture_div_files -gt 0 ]; then
        cat_label="content_diff"
    else
        cat_label="identical"
    fi
    missing_note=""
    [ -n "$missing_py" ] && missing_note="py_missing:${missing_py}"
    if [ -n "$missing_ru" ]; then
        missing_note="${missing_note} ru_missing:${missing_ru}"
    fi
    summary_rows+=("$stem|$cat_label|files:$fixture_div_files lines:$fixture_diff_lines|$missing_note|$samples|$WORK/$stem.samples")
done

# ── 汇总表 ──
echo ""
echo "=== dual_engine_diff summary ==="
printf '%-38s %-12s %-28s %s\n' "fixture" "category" "divergence" "missing/extra"
for row in "${summary_rows[@]}"; do
    IFS='|' read -r stem cat div miss samples spath <<< "$row"
    printf '%-38s %-12s %-28s %s\n' "$stem" "$cat" "$div" "$miss"
done
echo ""
if [ -n "${DUAL_DIFF_MAX_LINES:-}" ]; then
    if [ -n "$BUDGET_SRC" ]; then
        echo "budget: DUAL_DIFF_MAX_LINES=$DUAL_DIFF_MAX_LINES (baseline: ${BUDGET_SRC#$REPO_ROOT/})"
    else
        echo "budget: DUAL_DIFF_MAX_LINES=$DUAL_DIFF_MAX_LINES (env override)"
    fi
else
    echo "budget: strict (diff_lines must be 0; no DUAL_DIFF_MAX_LINES / baseline)"
fi
echo "totals: fixtures=$total_fixtures diverged_files=$total_diverged_files diff_lines=$total_diff_lines engine_fails=$total_engine_fails file_set_divs=$total_set_divs"

# ── 分歧样例（每 fixture 前 $SAMPLE_N 条）──
for row in "${summary_rows[@]}"; do
    IFS='|' read -r stem cat div miss samples spath <<< "$row"
    if [ "$cat" != "identical" ] && [ -n "$spath" ] && [ -f "$spath" ]; then
        echo ""
        echo "--- $stem ($cat) ---"
        head -60 "$spath"
    fi
done

if [ "${KEEP:-0}" = "1" ]; then
    echo ""
    echo "workdir kept: $WORK"
fi

# Issue #144 R1-R4 (PR #145 review, gh_comment 4731279926): engine failures
# and file-set mismatches are divergence too — they must force non-zero exit.
# DUAL_DIFF_MAX_LINES (optional; falls back to .dual-diff-baseline, issue
# #183) budgets known content divergences; it never excuses engine_fails or
# file_set_divs.
content_ok=0
if [ -n "${DUAL_DIFF_MAX_LINES:-}" ]; then
    case "$DUAL_DIFF_MAX_LINES" in
        ''|*[!0-9]*) echo "dual_engine_diff: DUAL_DIFF_MAX_LINES must be a non-negative integer" >&2; exit 2;;
    esac
    # 预算模式下 diverged_files 仅为信息量；行数预算内即视为内容面通过。
    [ "$total_diff_lines" -le "$DUAL_DIFF_MAX_LINES" ] && content_ok=1
else
    [ "$total_diff_lines" -eq 0 ] && [ "$total_diverged_files" -eq 0 ] && content_ok=1
fi
[ "$content_ok" -eq 1 ] && [ "$total_engine_fails" -eq 0 ] && [ "$total_set_divs" -eq 0 ]
