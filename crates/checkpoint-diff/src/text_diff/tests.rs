#![cfg(test)]

use super::hunks::replacement_view;
use super::{
    build_hunks, classify_content, diff_file_content, diff_lines, split_lines, BINARY_SNIFF_BYTES,
    CONTENT_BINARY, CONTENT_TEXT, HUNKS_COMPLETE, HUNKS_REPLACED, HUNKS_TOO_LARGE,
    HUNKS_TOO_MANY_LINES, HUNKS_TRUNCATED, MAX_DIFF_FILE_BYTES, MAX_DIFF_LINES,
};
use checkpoint_format::JsonValue;

fn lines(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn hunk_field(hunk: &JsonValue, key: &str) -> i64 {
    hunk.as_object()
        .and_then(|o| o.get(key))
        .and_then(JsonValue::as_int)
        .unwrap_or_else(|| panic!("hunk lacks integer {key}"))
}

fn hunk_lines(hunk: &JsonValue) -> Vec<(&str, Option<i64>, Option<i64>, &str)> {
    hunk.as_object()
        .and_then(|o| o.get("lines"))
        .and_then(JsonValue::as_array)
        .expect("hunk lines")
        .iter()
        .map(|line| {
            let object = line.as_object().expect("line object");
            let t = object.get("t").and_then(JsonValue::as_str).expect("t");
            let old = object.get("old").and_then(JsonValue::as_int);
            let new = object.get("new").and_then(JsonValue::as_int);
            let text = object
                .get("text")
                .and_then(JsonValue::as_str)
                .expect("text");
            (t, old, new, text)
        })
        .collect()
}

/// The unified-diff reconstruction law: walking the hunks in order —
/// skipping unchanged lines on both sides together, taking ctx/del from
/// the old side and emitting ctx/add into the new — must rebuild `new`
/// from `old` exactly.
fn assert_hunks_reconstruct(old: &[String], new: &[String], hunks: &[JsonValue]) {
    let mut pos_old = 0usize;
    let mut out: Vec<&str> = Vec::new();
    for hunk in hunks {
        let old_start = hunk_field(hunk, "old_start") as usize;
        let old_count = hunk_field(hunk, "old_lines") as usize;
        let skip = if old_count > 0 {
            old_start - 1 - pos_old
        } else {
            // Pure addition: sits AFTER old line `old_start` (0-based).
            old_start - pos_old
        };
        assert!(
            pos_old + skip <= old.len(),
            "hunk starts past the end of the old side"
        );
        out.extend(old[pos_old..pos_old + skip].iter().map(String::as_str));
        pos_old += skip;
        for (t, line_old, line_new, text) in hunk_lines(hunk) {
            match t {
                "ctx" | "del" => {
                    assert_eq!(
                        old.get(pos_old).map(String::as_str),
                        Some(text),
                        "old-side text mismatch"
                    );
                    assert_eq!(line_old, Some(pos_old as i64 + 1));
                    if t == "ctx" {
                        assert!(line_new.is_some());
                        out.push(text);
                    } else {
                        assert!(line_new.is_none());
                    }
                    pos_old += 1;
                }
                _ => {
                    assert!(line_old.is_none());
                    out.push(text);
                }
            }
        }
    }
    out.extend(old[pos_old..].iter().map(String::as_str));
    let rebuilt: Vec<String> = out.into_iter().map(str::to_string).collect();
    assert_eq!(rebuilt, new, "hunks must rebuild the new side");
}

/// Brute-force minimal edit distance (insert/delete cost 1) for small
/// inputs — the oracle the greedy walk is checked against.
fn dp_distance(a: &[String], b: &[String]) -> usize {
    let n = a.len();
    let m = b.len();
    let mut table = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in table.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in table[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            table[i][j] = if a[i - 1] == b[j - 1] {
                table[i - 1][j - 1]
            } else {
                1 + table[i - 1][j].min(table[i][j - 1])
            };
        }
    }
    table[n][m]
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

#[test]
fn myers_matches_brute_force_on_small_cases() {
    let alphabet = ["a", "b", "c"];
    let mut rng = Rng(0x2545F4914F6CDD1D);
    for _case in 0..300 {
        let mut build = || {
            (0..rng.below(8))
                .map(|_| alphabet[rng.below(3)].to_string())
                .collect::<Vec<_>>()
        };
        let a = build();
        let b = build();
        let script = diff_lines(&a, &b);
        assert!(script.complete);
        assert_eq!(
            script.distance,
            Some(dp_distance(&a, &b)),
            "a={a:?} b={b:?}"
        );
        // Runs concatenate back to BOTH sides exactly.
        let (mut pa, mut pb) = (0usize, 0usize);
        for run in &script.runs {
            match run.t {
                "ctx" => {
                    for k in 0..run.count {
                        assert_eq!(a[pa + k], b[pb + k]);
                    }
                    pa += run.count;
                    pb += run.count;
                }
                "del" => pa += run.count,
                _ => pb += run.count,
            }
        }
        assert_eq!((pa, pb), (a.len(), b.len()));
    }
}

#[test]
fn identical_inputs_produce_an_empty_complete_script() {
    let text = lines(&["same", "lines", "only"]);
    let script = diff_lines(&text, &text);
    assert!(script.complete);
    assert_eq!(script.distance, Some(0));
    assert_eq!(script.changed_lines, Some(0));
    assert_eq!(script.runs.len(), 1);
    assert_eq!(script.runs[0].count, 3);
}

#[test]
fn empty_versus_text_is_a_whole_file_addition() {
    let a: Vec<String> = Vec::new();
    let b = lines(&["one"]);
    let script = diff_lines(&a, &b);
    assert_eq!(script.changed_lines, Some(1));
    let built = build_hunks(&a, &b, &script.runs, 3, 2000);
    assert_eq!(built.state, HUNKS_COMPLETE);
    let header = built.hunks[0]
        .as_object()
        .and_then(|o| o.get("header"))
        .and_then(JsonValue::as_str)
        .expect("header")
        .to_string();
    assert_eq!(header, "@@ -0,0 +1,1 @@");
}

#[test]
fn pure_addition_sits_after_old_line_zero_length_convention() {
    let a = Vec::new();
    let b = lines(&["first", "second"]);
    let script = diff_lines(&a, &b);
    let built = build_hunks(&a, &b, &script.runs, 3, 2000);
    let hunk = &built.hunks[0];
    assert_eq!(hunk_field(hunk, "old_start"), 0);
    assert_eq!(hunk_field(hunk, "old_lines"), 0);
    assert_eq!(hunk_field(hunk, "new_start"), 1);
    assert_eq!(hunk_field(hunk, "new_lines"), 2);
    assert_hunks_reconstruct(&a, &b, &built.hunks);
}

#[test]
fn pure_deletion_uses_new_side_zero_length_convention() {
    let a = lines(&["gone"]);
    let b: Vec<String> = Vec::new();
    let script = diff_lines(&a, &b);
    let built = build_hunks(&a, &b, &script.runs, 3, 2000);
    let hunk = &built.hunks[0];
    assert_eq!(hunk_field(hunk, "old_start"), 1);
    assert_eq!(hunk_field(hunk, "old_lines"), 1);
    assert_eq!(hunk_field(hunk, "new_start"), 0);
    assert_eq!(hunk_field(hunk, "new_lines"), 0);
    let header = hunk.as_object().unwrap().get("header").cloned().unwrap();
    assert_eq!(
        checkpoint_format::stringify_json(&header).unwrap(),
        "\"@@ -1,1 +0,0 @@\""
    );
}

#[test]
fn maximum_context_matches_context_covering_the_whole_file() {
    let from = b"before\nold\nbetween\nalso old\nafter\n";
    let to = b"before\nnew\nbetween\nalso new\nafter\n";
    let whole_file = diff_file_content(from, to, 5, 20);
    let maximum = diff_file_content(from, to, usize::MAX, 20);
    assert_eq!(maximum.state, whole_file.state);
    assert_eq!(maximum.hunks, whole_file.hunks);
}

#[test]
fn changes_within_two_contexts_merge_into_one_hunk() {
    // Two one-line edits 4 flat rows apart (<= 2*context=6): ONE hunk.
    let a = lines(&["a", "x1", "k", "k", "k", "k", "y1", "b"]);
    let b = lines(&["a", "X1", "k", "k", "k", "k", "Y1", "b"]);
    let script = diff_lines(&a, &b);
    let built = build_hunks(&a, &b, &script.runs, 3, 2000);
    assert_eq!(built.hunks.len(), 1); // MUTANT:hunks-never-merge territory
    assert_hunks_reconstruct(&a, &b, &built.hunks);

    // Six rows apart (> 2*context=6 between change indices): TWO hunks.
    let a = lines(&["a", "x1", "k", "k", "k", "k", "k", "k", "y1", "b"]);
    let b = lines(&["a", "X1", "k", "k", "k", "k", "k", "k", "Y1", "b"]);
    let script = diff_lines(&a, &b);
    let built = build_hunks(&a, &b, &script.runs, 3, 2000);
    assert_eq!(built.hunks.len(), 2);
    assert_hunks_reconstruct(&a, &b, &built.hunks);
}

#[test]
fn row_budget_truncates_at_a_hunk_boundary_and_counts_the_rest() {
    // Three separated single-line edits; each hunk costs 7 rows with
    // context 3. maxRows 14 admits exactly two whole hunks.
    let mut a = vec!["top".to_string()];
    let mut b = vec!["top".to_string()];
    for index in 0..3 {
        for pad in 0..10 {
            let filler = format!("{index}-{pad}");
            a.push(filler.clone());
            b.push(filler);
        }
        a.push(format!("old-{index}"));
        b.push(format!("NEW-{index}"));
    }
    a.push("bottom".to_string());
    b.push("bottom".to_string());
    let script = diff_lines(&a, &b);
    let built = build_hunks(&a, &b, &script.runs, 3, 14);
    assert_eq!(built.state, HUNKS_TRUNCATED);
    assert_eq!(built.rows, 14);
    // Each edit is a del+add pair: 3 edits = 6 changed rows, 2 hunks
    // shown carry 4 of them.
    assert_eq!(built.more_changes, 2); // MUTANT:truncation-hides-what-it-dropped
                                       // Headers count what is beneath them, never mid-hunk cuts:
                                       // lines = old_count + new_count - ctx (ctx rows belong to both sides).
    for hunk in &built.hunks {
        let old_count = hunk_field(hunk, "old_lines") as usize;
        let new_count = hunk_field(hunk, "new_lines") as usize;
        let rows = hunk_lines(hunk);
        let ctx = rows.iter().filter(|(t, ..)| *t == "ctx").count();
        assert_eq!(rows.len(), old_count + new_count - ctx);
    }
    // Reconstruction holds for COMPLETE hunk sets; a truncated tail is
    // cut mid-change by design.
    let rebuilt = build_hunks(&a, &b, &script.runs, 3, usize::MAX);
    assert_eq!(rebuilt.state, HUNKS_COMPLETE);
    assert_hunks_reconstruct(&a[..], &b[..], &rebuilt.hunks);
}

#[test]
fn distance_ceiling_turns_into_the_replacement_view() {
    // 751 disjoint lines each way: D = 1502 > 1500 → too-different →
    // replaced view end-to-end.
    let a: Vec<String> = (0..751).map(|i| format!("a{i}")).collect();
    let b: Vec<String> = (0..751).map(|i| format!("b{i}")).collect();
    let bytes_a = a.join("\n").into_bytes();
    let bytes_b = b.join("\n").into_bytes();
    let diff = diff_file_content(&bytes_a, &bytes_b, 3, 2000);
    assert_eq!(diff.state, HUNKS_REPLACED);
    assert_eq!(diff.content, Some(CONTENT_TEXT));
    assert_eq!(diff.final_newline, None);
    assert_eq!(diff.hunks.len(), 1);
    let hunk = &diff.hunks[0];
    assert_eq!(hunk_field(hunk, "old_lines"), 751);
    assert_eq!(hunk_field(hunk, "new_lines"), 751);
    assert_eq!(diff.more_changes, Some(0));

    // Exactly at the ceiling: D = 1500 completes normally.
    let a: Vec<String> = (0..750).map(|i| format!("a{i}")).collect();
    let b: Vec<String> = (0..750).map(|i| format!("b{i}")).collect();
    let script = diff_lines(&a, &b);
    assert!(script.complete);
    assert_eq!(script.distance, Some(1500));
}

#[test]
fn replacement_view_stops_at_max_rows_and_counts_both_files() {
    // MUTANT:replacement-shows-only-the-old-side
    let a: Vec<String> = (0..30).map(|i| format!("a{i}")).collect();
    let b: Vec<String> = (0..40).map(|i| format!("b{i}")).collect();
    let view = replacement_view(&a, &b, 45);
    assert_eq!(view.state, HUNKS_REPLACED);
    assert_eq!(view.rows, 45);
    assert_eq!(view.more_changes, 30 + 40 - 45);
    let hunk = &view.hunks[0];
    // Header counts WHAT IS BENEATH IT.
    assert_eq!(hunk_field(hunk, "old_lines"), 30);
    assert_eq!(hunk_field(hunk, "new_lines"), 15);
}

#[test]
fn binary_sniff_nul_in_window() {
    // MUTANT:binary-sniff-ignores-nul
    let classified = classify_content(b"plain text \0 with a NUL");
    assert_eq!(classified.content, CONTENT_BINARY);
    assert_eq!(
        classified.reason,
        Some("a NUL byte in the first bytes of the file")
    );
}

#[test]
fn binary_sniff_invalid_utf8_anywhere() {
    // MUTANT:binary-sniff-accepts-invalid-utf8
    let mut bytes = vec![b'x'; BINARY_SNIFF_BYTES + 100];
    bytes[BINARY_SNIFF_BYTES + 50] = 0xFF; // lone continuation byte
    let classified = classify_content(&bytes);
    assert_eq!(classified.content, CONTENT_BINARY);
    assert_eq!(
        classified.reason,
        Some("not valid UTF-8, so it has no lines to show")
    );
}

#[test]
fn sniff_window_is_a_heuristic_nul_beyond_it_reads_as_text() {
    // A NUL past byte 8000 in an otherwise valid UTF-8 body reads as
    // text and its hunks will contain that NUL — stated, not pretended
    // away.
    let mut bytes = vec![b'a'; BINARY_SNIFF_BYTES];
    bytes.push(0);
    let classified = classify_content(&bytes);
    assert_eq!(classified.content, CONTENT_TEXT);
    assert!(classified.text.is_some());
}

#[test]
fn size_ceiling_refuses_by_name() {
    // MUTANT:diff-reads-any-size
    let big = vec![b'x'; MAX_DIFF_FILE_BYTES + 1];
    let diff = diff_file_content(&big, b"small", 3, 2000);
    assert_eq!(diff.state, HUNKS_TOO_LARGE);
    assert_eq!(
        diff.detail,
        Some("over the 8388608-byte line-diff ceiling".to_string())
    );
    assert_eq!(diff.content, None);
}

#[test]
fn line_ceiling_refuses_by_name() {
    // MUTANT:diff-ignores-the-line-ceiling
    let many: Vec<String> = std::iter::repeat_n("x".to_string(), MAX_DIFF_LINES + 1).collect();
    let few: Vec<String> = vec!["y".to_string()];
    let script = diff_lines(&many, &few);
    assert!(!script.complete);
    assert_eq!(script.reason, Some(HUNKS_TOO_MANY_LINES));
    // At the ceiling exactly: a 50k-line file against itself minus one
    // edit still diffs (small distance, huge line count).
    let mut exact: Vec<String> = std::iter::repeat_n("x".to_string(), MAX_DIFF_LINES).collect();
    exact[0] = "y".to_string();
    let mut same = exact.clone();
    same[0] = "x".to_string();
    assert!(diff_lines(&exact, &same).complete);
}

#[test]
fn split_lines_final_newline_facts() {
    // MUTANT:split-invents-a-trailing-line
    assert_eq!(split_lines(""), (Vec::<String>::new(), true));
    let (lines_out, final_newline) = split_lines("a\nb");
    assert_eq!(lines_out, vec!["a".to_string(), "b".to_string()]);
    assert!(!final_newline);
    let (lines_out, final_newline) = split_lines("a\nb\n");
    assert_eq!(lines_out, vec!["a".to_string(), "b".to_string()]);
    assert!(final_newline);
}

#[test]
fn crlf_carriage_return_stays_in_the_line() {
    // ON "\n" ONLY: a CRLF file rewritten LF has genuinely changed, so
    // the CR stays visible in the row text.
    let (lines_out, _) = split_lines("a\r\nb\r\n");
    assert_eq!(lines_out, vec!["a\r".to_string(), "b\r".to_string()]);
    let a = lines(&["a\r", "tail"]);
    let b = lines(&["a", "tail"]);
    let script = diff_lines(&a, &b);
    // "a\r" -> "a" is one deletion + one addition: 2 changed rows.
    assert_eq!(script.changed_lines, Some(2));
}
