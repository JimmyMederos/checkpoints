//! The commands that ckpt prints between backticks.

/// What stands between backticks in `text` and begins with `head`: up to as
/// many as stand before it. A path outside of a command can have one too.
pub fn starting<'a>(text: &'a str, head: &str) -> Vec<&'a str> {
    let mut found = Vec::new();
    for (at, _) in text.match_indices(head) {
        let before = &text[..at];
        let fence = before.len() - before.trim_end_matches('`').len();
        let command = &text[at..];
        let mut end = 0;
        while let Some(next) = command[end..].find('`').filter(|_| fence > 0) {
            let next = end + next;
            let rest = &command[next..];
            let run = rest.len() - rest.trim_start_matches('`').len();
            if run == fence {
                found.push(&command[..next]);
                break;
            }
            end = next + run;
        }
    }
    found
}

/// The commands between backticks in `text` that name `flag`.
pub fn advised<'a>(text: &'a str, flag: &str) -> Vec<&'a str> {
    let all = starting(text, "ckpt ").into_iter();
    all.filter(|part| part.contains(flag)).collect()
}
