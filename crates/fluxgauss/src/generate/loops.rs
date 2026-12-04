//! Issue #167: static termination analysis for generated `while` loops.
//!
//! The IT/unit-test generators historically disabled every proc whose body
//! contained a `while (true)` or `while (running …)` line, because an
//! unbounded loop hangs the test. Most emitted loops are in fact bounded:
//!
//! - `LOOP … END LOOP` always emits `int _loopGuardN = 0;` plus
//!   `if (++_loopGuardN > 1000) { break; }` (statement.rs).
//! - Cursor `LOOP/FETCH` emits `found = idx < result.size();` plus
//!   `if (!found) { break; }` — the collection is materialized once, so the
//!   index strictly increases and the loop exits when the cursor is
//!   exhausted (empty collection exits on the first iteration).
//! - GOTO state machines emit `while (running && _smGuard++ < 10000)`.
//!
//! `loop_is_bounded` scans the generated Java lines with a brace/block
//! stack and reports whether the loop opened at `open_idx` contains a
//! `break`/`return`/`throw` (or `running = false` for `while (running …)`)
//! that escapes it — i.e. not captured by an inner `for`/`while`/`do`/
//! `switch`. Guard counters (`_loopGuard`, `_smGuard`) inside the loop
//! header itself also count as bounded.
//!
//! Python-port note (#150 while-loop family): the same analysis applies to
//! `converter/flux_gauss.py` `java_logic_lines` — LOOP already emits
//! `_loopGuard` there too; port `loop_is_bounded` verbatim (it operates on
//! generated Java text, engine-agnostic).

/// Kind of brace-delimited block for break-capture analysis.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BlockKind {
    /// `for` / `while` / `do` / `switch` — an unlabeled `break` inside is
    /// captured by this block and does NOT exit an enclosing loop.
    Loop,
    /// `if` / `else` / `try` / `catch` / `finally` / plain `{` / lambda —
    /// `break`/`continue` pass through to the enclosing loop.
    Other,
}

/// Strip `//` line comments, `/* … */` block comments, and string/char
/// literals so brace/keyword scanning sees only code structure. Generated
/// code is one statement per line; an unterminated `/*` truncates the line
/// (block comments spanning lines are rare and conservative either way).
fn strip_java_noise(line: &str) -> String {
    let b = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut in_str = false;
    let mut in_char = false;
    let mut in_block = false;
    while i < b.len() {
        let c = b[i];
        let next = *b.get(i + 1).unwrap_or(&0);
        if in_block {
            if c == b'*' && next == b'/' {
                in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_str {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if in_char {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'\'' {
                in_char = false;
            }
            i += 1;
            continue;
        }
        if c == b'/' && next == b'/' {
            break;
        }
        if c == b'/' && next == b'*' {
            in_block = true;
            i += 2;
            continue;
        }
        if c == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        if c == b'\'' {
            in_char = true;
            i += 1;
            continue;
        }
        out.push(c as char);
        i += 1;
    }
    out
}

/// The statement keyword starting a (possibly labeled) header, lowercased.
/// `mainLoop: while (true) {` → `"while"`; `} else if (x) {` → `"else"`.
fn stmt_keyword(clean_line: &str) -> String {
    let t = clean_line.trim_start().trim_start_matches(['}', ';']).trim_start();
    // Strip a leading `label:` (single identifier followed by colon).
    let bytes = t.as_bytes();
    let mut i = 0;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    let mut rest = t;
    if i > 0 && i < bytes.len() && bytes[i] == b':' && !t[..i].chars().next().is_some_and(|c| c.is_ascii_digit()) {
        rest = t[i + 1..].trim_start();
    }
    let kw_end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len());
    rest[..kw_end].to_lowercase()
}

/// Classify the block opened by a `{` on a line whose statement keyword is
/// `kw` (see `stmt_keyword`).
fn block_kind(kw: &str) -> BlockKind {
    match kw {
        "for" | "foreach" | "while" | "do" | "switch" => BlockKind::Loop,
        _ => BlockKind::Other,
    }
}

/// Label declared by a line like `name: while (…) {` or `name: {`.
fn declared_label(clean_line: &str) -> Option<String> {
    let t = clean_line.trim_start().trim_start_matches(['}', ';']).trim_start();
    let colon = t.find(':')?;
    let head = &t[..colon];
    if head.is_empty()
        || head.contains(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        || head.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        return None;
    }
    // `case 1:` / ternary `a ? b : c` / `::` casts must not match.
    let after = t[colon + 1..].trim_start();
    if after.is_empty() || after.starts_with(':') {
        return None;
    }
    // `default:` inside switch is not a usable break label target for our
    // purposes but is harmless to record; `case` labels contain spaces or
    // digits-first and were filtered above.
    Some(head.to_string())
}

/// Scan a brace-free code segment for loop-terminating constructs.
/// Returns `(unlabeled_break, labeled_breaks, method_exit, running_false)`.
fn scan_terminators(seg: &str) -> (bool, Vec<String>, bool, bool) {
    let mut unlabeled = false;
    let mut labeled = Vec::new();
    let mut method_exit = false;
    static KW_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\b(break|return|throw)\b([^;{}]*)").unwrap());
    static RUN_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\brunning\s*=\s*false\b").unwrap());
    for cap in KW_RE.captures_iter(seg) {
        match &cap[1] {
            "break" => {
                let tail = cap[2].trim();
                let first = tail.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).find(|t| !t.is_empty());
                match first {
                    Some(l) if tail.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') => {
                        labeled.push(l.to_string());
                    }
                    _ => unlabeled = true,
                }
            }
            _ => method_exit = true,
        }
    }
    let running_false = RUN_RE.is_match(seg);
    (unlabeled, labeled, method_exit, running_false)
}

/// Evaluate terminator keywords in one code segment (text between braces)
/// against the current block stack.
#[allow(clippy::too_many_arguments)]
fn eval_segment(
    seg: &str,
    stack: &[BlockKind],
    base: usize,
    is_running_loop: bool,
    labels_inside: &std::collections::HashSet<String>,
) -> bool {
    if seg.trim().is_empty() {
        return false;
    }
    let (unlabeled_break, labeled_breaks, method_exit, running_false) = scan_terminators(seg);
    if method_exit || (is_running_loop && running_false) {
        return true;
    }
    // Loop-kind blocks strictly inside our loop capture unlabeled breaks.
    let inner_loop = base != usize::MAX && stack.len() > base + 1 && stack[base + 1..].contains(&BlockKind::Loop);
    if unlabeled_break && !inner_loop {
        return true;
    }
    // A labeled break exits the analysed loop unless its label names a
    // block declared inside the body (then it only exits that block).
    labeled_breaks.iter().any(|l| !labels_inside.contains(l))
}

/// Does the loop whose `{` opens at `open_idx` provably terminate?
///
/// Analyses `while (true)` / `while (running …)` headers (optionally
/// label-prefixed) plus `do {` bodies. Returns `true` when a
/// `break`/`return`/`throw` escapes the loop, the header carries an
/// iteration guard (`_loopGuard`, `_smGuard`), or a `running = false`
/// assignment is reachable for `while (running …)` loops.
///
/// Faithful `while (cond)` loops are out of scope — callers only invoke
/// this for the unbounded-header shapes the disable heuristic covers.
pub(crate) fn loop_is_bounded(lines: &[String], open_idx: usize) -> bool {
    if open_idx >= lines.len() {
        return false;
    }
    let open_clean = strip_java_noise(&lines[open_idx]);
    let kw = stmt_keyword(&open_clean);
    let header_lower = open_clean.to_lowercase();
    let is_true_loop =
        kw == "while" && regex::Regex::new(r"\(\s*true\s*\)").map(|re| re.is_match(&header_lower)).unwrap_or(false);
    let is_running_loop = kw == "while" && header_lower.contains("running");
    let is_do_loop = kw == "do";
    // Iteration guards in the header itself bound the loop by construction.
    if header_lower.contains("_smguard") || header_lower.contains("_loopguard") {
        return true;
    }
    if !(is_true_loop || is_running_loop || is_do_loop) {
        return false;
    }

    // Brace/block scan. `stack` holds BlockKind for every open brace;
    // `base` is the stack index of the analysed loop's own entry.
    let mut stack: Vec<BlockKind> = Vec::new();
    let mut labels_inside: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut base = usize::MAX;

    for (li, raw) in lines.iter().enumerate().skip(open_idx) {
        let clean = strip_java_noise(raw);
        let kw = stmt_keyword(&clean);
        let kind = block_kind(&kw);
        // A label declared on THIS line belongs to the block opened by this
        // line's `{` — record it only for lines after open_idx (the loop's
        // own label must not shield `break <ownLabel>`).
        let line_label = if li == open_idx { None } else { declared_label(&clean) };

        let mut seg = String::new();
        let mut terminated = false;
        let mut body_done = false;
        for c in clean.chars() {
            match c {
                '{' => {
                    if eval_segment(&seg, &stack, base, is_running_loop, &labels_inside) {
                        terminated = true;
                    }
                    seg.clear();
                    if let Some(l) = &line_label {
                        labels_inside.insert(l.clone());
                    }
                    stack.push(kind);
                    if li == open_idx && base == usize::MAX {
                        base = stack.len() - 1;
                    }
                }
                '}' => {
                    if eval_segment(&seg, &stack, base, is_running_loop, &labels_inside) {
                        terminated = true;
                    }
                    seg.clear();
                    stack.pop();
                    if base != usize::MAX && stack.len() <= base {
                        body_done = true;
                        break;
                    }
                }
                _ => seg.push(c),
            }
            if terminated {
                break;
            }
        }
        if !terminated {
            terminated = eval_segment(&seg, &stack, base, is_running_loop, &labels_inside);
        }
        if terminated {
            return true;
        }
        if body_done {
            break;
        }
    }
    false
}

/// Does this generated line open an unbounded-header loop
/// (`while (true)` / `while (running …)`, label prefix allowed)?
/// Faithful `while (cond)` loops return `false` — same coverage as the
/// historical disable heuristic.
pub(crate) fn is_unbounded_while_header(line: &str) -> bool {
    let clean = strip_java_noise(line);
    let kw = stmt_keyword(&clean);
    if kw != "while" {
        return false;
    }
    let lower = clean.to_lowercase();
    let is_true = regex::Regex::new(r"\(\s*true\s*\)").map(|re| re.is_match(&lower)).unwrap_or(false);
    is_true || lower.contains("running")
}

/// Does `lines` contain at least one `while (true)`/`while (running …)`
/// loop that `loop_is_bounded` cannot prove terminating?
pub(crate) fn has_unbounded_loop(lines: &[String]) -> bool {
    lines.iter().enumerate().any(|(i, l)| is_unbounded_while_header(l) && !loop_is_bounded(lines, i))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn cursor_loop_with_found_break_is_bounded() {
        let l = lines(&[
            "while (true) {",
            "    if (++_loopGuard1 > 1000) { break; }",
            "    __st.found = __st.cIdx < __st.cResult.size();",
            "    if (__st.found) {",
            "        __st._row = __st.cResult.get(__st.cIdx);",
            "        __st.cIdx++;",
            "    }",
            "    if (!__st.found) { break; }",
            "}",
        ]);
        assert!(loop_is_bounded(&l, 0));
    }

    #[test]
    fn naked_while_true_without_exit_is_unbounded() {
        let l = lines(&["while (true) {", "    x++;", "}"]);
        assert!(!loop_is_bounded(&l, 0));
    }

    #[test]
    fn break_inside_inner_for_does_not_count() {
        let l =
            lines(&["while (true) {", "    for (int i = 0; i < 3; i++) {", "        if (x) { break; }", "    }", "}"]);
        assert!(!loop_is_bounded(&l, 0));
    }

    #[test]
    fn break_inside_if_counts() {
        let l = lines(&["while (true) {", "    if (!found) { break; }", "    x++;", "}"]);
        assert!(loop_is_bounded(&l, 0));
    }

    #[test]
    fn return_inside_loop_counts() {
        let l = lines(&["while (true) {", "    if (done) { return; }", "}"]);
        assert!(loop_is_bounded(&l, 0));
    }

    #[test]
    fn labeled_while_true_with_own_label_break() {
        let l = lines(&["mainLoop: while (true) {", "    if (x) { break mainLoop; }", "}"]);
        assert!(loop_is_bounded(&l, 0));
    }

    #[test]
    fn labeled_break_to_inner_label_does_not_count() {
        let l = lines(&[
            "while (true) {",
            "    inner: for (int i = 0; i < 3; i++) {",
            "        if (x) { break inner; }",
            "    }",
            "}",
        ]);
        assert!(!loop_is_bounded(&l, 0));
    }

    #[test]
    fn sm_guard_header_is_bounded() {
        let l = lines(&["while (running && _smGuard++ < 10000) {", "    x++;", "}"]);
        assert!(loop_is_bounded(&l, 0));
    }

    #[test]
    fn running_false_assignment_terminates_running_loop() {
        let l = lines(&["while (running) {", "    if (x) {", "        running = false;", "    }", "}"]);
        assert!(loop_is_bounded(&l, 0));
    }

    #[test]
    fn braces_in_strings_and_comments_ignored() {
        let l = lines(&[
            "while (true) {",
            "    String s = \"}{\\\"\"; // } {",
            "    /* } { */ if (!found) { break; }",
            "}",
        ]);
        assert!(loop_is_bounded(&l, 0));
    }

    #[test]
    fn nested_while_inner_break_only() {
        let l = lines(&["while (true) {", "    while (inner) {", "        if (x) { break; }", "    }", "}"]);
        assert!(!loop_is_bounded(&l, 0));
    }

    #[test]
    fn plain_while_cond_not_analyzed() {
        let l = lines(&["while (i < n) {", "    if (x) { break; }", "}"]);
        assert!(!loop_is_bounded(&l, 0));
    }
}
