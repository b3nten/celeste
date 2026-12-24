pub(crate) const EDIT_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const DIFF_SOURCE_BYTES: usize = 1 << 20;

pub(crate) fn uses_crlf(text: &str) -> bool {
    let count = text.matches('\n').count();
    count > 0 && text.matches("\r\n").count() * 2 >= count
}

pub(crate) fn to_crlf(text: &str) -> String {
    to_lf(text).replace('\n', "\r\n")
}

pub(crate) fn to_lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

pub(crate) fn strip_terminator(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

pub struct Hunk {
    pub line: Option<usize>,
    pub old: String,
    pub new: String,
}

pub fn diff_summary(title: &str, hunks: &[Hunk], count: usize, limit: usize) -> String {
    let mut out = title[..title.floor_char_boundary(limit)].to_string();
    for (index, hunk) in hunks.iter().enumerate() {
        if out.len() + hunk.old.len() + hunk.new.len() > limit {
            return omitted(out, count - index, limit);
        }
        let (head, removed, added) = middle_lines(&hunk.old, &hunk.new);
        let mut rows = Vec::new();
        if let Some(line) = hunk.line {
            rows.push(format!("@@ line {} @@", line + head));
        }
        rows.extend(removed.into_iter().map(|row| format!("-{row}")));
        rows.extend(added.into_iter().map(|row| format!("+{row}")));
        let body = rows.join("\n");
        if out.len() + 1 + body.len() > limit {
            return omitted(out, count - index, limit);
        }
        out.push('\n');
        out.push_str(&body);
    }
    out
}

fn omitted(mut text: String, count: usize, limit: usize) -> String {
    let note = format!("\n…{} not shown…", plural(count, "edit"));
    text.truncate(text.floor_char_boundary(limit.saturating_sub(note.len())));
    text.push_str(&note[..note.floor_char_boundary(limit)]);
    text
}

pub fn first_line(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() <= max {
        line.to_string()
    } else {
        format!("{}…", line.chars().take(max).collect::<String>())
    }
}

pub fn plural(count: usize, unit: &str) -> String {
    if count == 1 {
        return format!("1 {unit}");
    }
    let plural = if let Some(stem) = unit.strip_suffix('y') {
        format!("{stem}ies")
    } else if ["ch", "sh", "s", "x"].iter().any(|end| unit.ends_with(end)) {
        format!("{unit}es")
    } else {
        format!("{unit}s")
    };
    format!("{count} {plural}")
}

pub(crate) fn shift_note(before: &str, after: &str) -> Option<String> {
    let lines = |text: &str| text.lines().count();
    let old = lines(before);
    let new = lines(after);
    let delta = new as i64 - old as i64;
    if delta == 0 {
        return None;
    }
    let head = before
        .lines()
        .zip(after.lines())
        .take_while(|(a, b)| a == b)
        .count();
    let tail = before
        .lines()
        .rev()
        .zip(after.lines().rev())
        .take(old.min(new) - head)
        .take_while(|(a, b)| a == b)
        .count();
    let below = old - tail;
    let note = if below == 0 {
        format!("every line shifted by {delta:+}")
    } else {
        format!("lines after {below} shifted by {delta:+}")
    };
    (tail > 0).then_some(note)
}

fn middle_lines<'a>(old: &'a str, new: &'a str) -> (usize, Vec<&'a str>, Vec<&'a str>) {
    let split = |text: &'a str| {
        if text.is_empty() {
            Vec::new()
        } else {
            text.split('\n').collect()
        }
    };
    let before: Vec<&str> = split(old);
    let after: Vec<&str> = split(new);
    let mut head = 0;
    while head < before.len() && head < after.len() && before[head] == after[head] {
        head += 1;
    }
    let mut tail = 0;
    while tail < before.len() - head
        && tail < after.len() - head
        && before[before.len() - 1 - tail] == after[after.len() - 1 - tail]
    {
        tail += 1;
    }
    (
        head,
        before[head..before.len() - tail].to_vec(),
        after[head..after.len() - tail].to_vec(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diff_shows_only_what_changed() {
        let summary = diff_summary(
            "Edited a.rs",
            &[Hunk {
                line: Some(10),
                old: "keep\nold one\nold two\nkeep too".to_string(),
                new: "keep\nnew\nkeep too".to_string(),
            }],
            1,
            4_000,
        );
        assert_eq!(
            summary,
            "Edited a.rs\n@@ line 11 @@\n-old one\n-old two\n+new"
        );
    }

    #[test]
    fn a_diff_covers_insertions_and_deletions() {
        let inserted = diff_summary(
            "Inserted",
            &[Hunk {
                line: Some(1),
                old: String::new(),
                new: "one\ntwo".to_string(),
            }],
            1,
            4_000,
        );
        assert_eq!(inserted, "Inserted\n@@ line 1 @@\n+one\n+two");

        let deleted = diff_summary(
            "Edited",
            &[Hunk {
                line: Some(4),
                old: "one\ntwo".to_string(),
                new: String::new(),
            }],
            1,
            4_000,
        );
        assert_eq!(deleted, "Edited\n@@ line 4 @@\n-one\n-two");
    }

    #[test]
    fn a_long_diff_says_what_it_left_out() {
        let hunk = |line| Hunk {
            line: Some(line),
            old: "before".to_string(),
            new: "after".to_string(),
        };
        let summary = diff_summary("Edited a.rs (3 edits)", &[hunk(1), hunk(2), hunk(3)], 3, 76);
        assert!(summary.starts_with("Edited a.rs (3 edits)\n@@ line 1 @@\n-before\n+after\n"));
        assert!(summary.ends_with("…2 edits not shown…"), "{summary}");
    }

    #[test]
    fn even_the_first_hunk_is_bounded() {
        let hunk = Hunk {
            line: Some(1),
            old: "a".into(),
            new: "☃".repeat(5000),
        };
        let summary = diff_summary("Edited", &[hunk], 1, 4000);
        assert!(summary.len() <= 4000);
        assert!(summary.ends_with("…1 edit not shown…"));
    }

    #[test]
    fn a_shift_note_names_the_lines_that_moved() {
        assert_eq!(
            shift_note("1\n2\n3\n4\n5\n", "1\n2\n2b\n3\n4\n5\n").as_deref(),
            Some("lines after 2 shifted by +1")
        );

        assert_eq!(
            shift_note("1\n2\n", "0\n1\n2\n").as_deref(),
            Some("every line shifted by +1")
        );

        assert_eq!(shift_note("1\n2\n3\n", "1\n2\n"), None);

        assert_eq!(shift_note("1\n2\n", "1\n3\n"), None);
    }

    #[test]
    fn a_summary_stays_on_one_line() {
        assert_eq!(first_line("  cargo test\nmore", 20), "cargo test");
        assert_eq!(first_line("abcdef", 3), "abc…");
        assert_eq!(first_line("", 3), "");
        assert_eq!(plural(1, "line"), "1 line");
        assert_eq!(plural(0, "line"), "0 lines");
        assert_eq!(plural(2, "entry"), "2 entries");
        assert_eq!(plural(2, "match"), "2 matches");
    }
}
