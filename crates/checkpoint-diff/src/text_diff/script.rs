//! Bounded Myers edit-script construction.

use super::config::{HUNKS_TOO_DIFFERENT, HUNKS_TOO_MANY_LINES, MAX_DIFF_LINES, MAX_EDIT_DISTANCE};

/// One edit-script run: `t` is `ctx`/`del`/`add`; `a` and `b` are zero-based
/// start indices into the two arrays.
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub t: &'static str,
    pub a: Option<usize>,
    pub b: Option<usize>,
    pub count: usize,
}

/// `diffLines`' answer: an edit script as RUNS, with honesty fields.
#[derive(Debug, Clone)]
pub struct LineScript {
    pub runs: Vec<Run>,
    /// `complete: false` is the ONLY way this reports a bound being hit.
    pub complete: bool,
    pub reason: Option<&'static str>,
    pub distance: Option<usize>,
    pub changed_lines: Option<usize>,
}

/// The edit script between two line arrays, as RUNS (`diffLines`,
/// text-diff.mjs:177-236).
pub fn diff_lines(a: &[String], b: &[String]) -> LineScript {
    diff_lines_bounded(a, b, MAX_EDIT_DISTANCE, MAX_DIFF_LINES)
}

pub fn diff_lines_bounded(
    a: &[String],
    b: &[String],
    max_edit_distance: usize,
    max_lines: usize,
) -> LineScript {
    if a.len() > max_lines || b.len() > max_lines {
        // MUTANT:diff-ignores-the-line-ceiling
        return LineScript {
            runs: Vec::new(),
            complete: false,
            reason: Some(HUNKS_TOO_MANY_LINES),
            distance: None,
            changed_lines: None,
        };
    }

    // COMMON PREFIX AND SUFFIX FIRST — a measured optimization carrying no
    // behavioural claim (text-diff.mjs:182-197): over the whole file the script
    // is still correct without it; what is lost is speed.
    let mut head = 0usize;
    while head < a.len() && head < b.len() && a[head] == b[head] {
        head += 1;
    }
    let mut tail = 0usize;
    while tail < a.len() - head
        && tail < b.len() - head
        && a[a.len() - 1 - tail] == b[b.len() - 1 - tail]
    {
        tail += 1;
    }

    let mid_a: Vec<&String> = a[head..a.len() - tail].iter().collect();
    let mid_b: Vec<&String> = b[head..b.len() - tail].iter().collect();

    // Interned to integers so the inner loop compares machine words; the table
    // is shared across both sides, which is the whole point (text-diff.mjs:199-210).
    fn intern_slice(
        ids: &mut std::collections::HashMap<String, i64>,
        lines: &[&String],
    ) -> Vec<i64> {
        lines
            .iter()
            .map(|line| {
                if let Some(known) = ids.get(line.as_str()) {
                    return *known;
                }
                let id = ids.len() as i64;
                ids.insert((*line).clone(), id);
                id
            })
            .collect()
    }
    let mut ids: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    let left = intern_slice(&mut ids, &mid_a);
    let right = intern_slice(&mut ids, &mid_b);

    let script = myers(&left, &right, max_edit_distance);
    let Some(script) = script else {
        return LineScript {
            runs: Vec::new(),
            complete: false,
            reason: Some(HUNKS_TOO_DIFFERENT),
            distance: None,
            changed_lines: None,
        };
    };

    // Assemble runs, merging consecutive runs of the same type
    // (text-diff.mjs:217-232).
    let mut runs: Vec<Run> = Vec::new();
    let push = |runs: &mut Vec<Run>,
                t: &'static str,
                a_start: Option<usize>,
                b_start: Option<usize>,
                count: usize| {
        if let Some(last) = runs.last_mut() {
            if last.t == t {
                last.count += count;
                return;
            }
        }
        runs.push(Run {
            t,
            a: a_start,
            b: b_start,
            count,
        });
    };
    if head > 0 {
        push(&mut runs, "ctx", Some(0), Some(0), head);
    }
    for step in &script.steps {
        match step.t {
            "ctx" => push(
                &mut runs,
                "ctx",
                Some(head + step.a.unwrap_or(0)),
                Some(head + step.b.unwrap_or(0)),
                step.count,
            ),
            "del" => push(
                &mut runs,
                "del",
                Some(head + step.a.unwrap_or(0)),
                None,
                step.count,
            ),
            _ => push(
                &mut runs,
                "add",
                None,
                Some(head + step.b.unwrap_or(0)),
                step.count,
            ),
        }
    }
    if tail > 0 {
        push(
            &mut runs,
            "ctx",
            Some(a.len() - tail),
            Some(b.len() - tail),
            tail,
        );
    }

    let changed: usize = runs
        .iter()
        .filter(|run| run.t != "ctx")
        .map(|run| run.count)
        .sum();
    LineScript {
        runs,
        complete: true,
        reason: None,
        distance: Some(script.distance),
        changed_lines: Some(changed),
    }
}

/// One backtracked Myers step (`{t, a, b, count}` from `backtrack`).
struct Step {
    t: &'static str,
    a: Option<usize>,
    b: Option<usize>,
    count: usize,
}

struct MyersResult {
    distance: usize,
    steps: Vec<Step>,
}

/// Greedy Myers, bounded (`myers`, text-diff.mjs:251-274). The bound IS the
/// loop's own limit: exceeding `max_d` costs exactly the work already done and
/// returns `None`. There is no arm here that returns a script it did not finish
/// finding.
fn myers(a: &[i64], b: &[i64], max_d: usize) -> Option<MyersResult> {
    let n = a.len();
    let m = b.len();
    let limit = max_d.min(n + m);
    let offset = limit + 1;
    let mut v = vec![0i32; 2 * limit + 3];
    let mut trace: Vec<Vec<i32>> = Vec::new();

    for d in 0..=limit {
        trace.push(v.clone());
        let mut k: i64 = -(d as i64);
        while k <= d as i64 {
            let down = k == -(d as i64)
                || (k != d as i64
                    && v[(offset as i64 + k - 1) as usize] < v[(offset as i64 + k + 1) as usize]);
            let mut x = if down {
                v[(offset as i64 + k + 1) as usize]
            } else {
                v[(offset as i64 + k - 1) as usize] + 1
            } as usize;
            let mut y = (x as i64 - k) as usize;
            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            v[(offset as i64 + k) as usize] = x as i32;
            if x >= n && y >= m {
                return Some(MyersResult {
                    distance: d,
                    steps: backtrack(&trace, offset, n, m),
                });
            }
            k += 2;
        }
    }
    None // MUTANT:myers-distance-ceiling-removed
}

/// Walk the recorded traces back into an ordered edit script of steps
/// (`backtrack`, text-diff.mjs:277-311). Adjacent same-type emissions merge
/// into one run whose start indices track backward.
fn backtrack(trace: &[Vec<i32>], offset: usize, n: usize, m: usize) -> Vec<Step> {
    let mut reversed: Vec<Step> = Vec::new();
    let emit = |reversed: &mut Vec<Step>,
                t: &'static str,
                a_index: Option<usize>,
                b_index: Option<usize>| {
        if let Some(last) = reversed.last_mut() {
            if last.t == t {
                last.count += 1;
                last.a = a_index;
                last.b = b_index;
                return;
            }
        }
        reversed.push(Step {
            t,
            a: a_index,
            b: b_index,
            count: 1,
        });
    };

    let mut x = n;
    let mut y = m;
    for d in (0..trace.len()).rev() {
        let v = &trace[d];
        let k = x as i64 - y as i64;
        let down = k == -(d as i64)
            || (k != d as i64
                && v[(offset as i64 + k - 1) as usize] < v[(offset as i64 + k + 1) as usize]);
        let prev_k = if down { k + 1 } else { k - 1 };
        let prev_x = v[(offset as i64 + prev_k) as usize] as usize;
        let prev_y = (prev_x as i64 - prev_k) as usize;
        while x > prev_x && y > prev_y {
            emit(&mut reversed, "ctx", Some(x - 1), Some(y - 1));
            x -= 1;
            y -= 1;
        }
        if d == 0 {
            break;
        }
        if down {
            emit(&mut reversed, "add", None, Some(y - 1));
        } else {
            emit(&mut reversed, "del", Some(x - 1), None);
        }
        x = prev_x;
        y = prev_y;
    }
    reversed.reverse();
    reversed
}
