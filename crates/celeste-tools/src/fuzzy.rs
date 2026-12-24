use crate::text::{EDIT_BYTES, to_crlf, to_lf};
use celeste_core::ToolError;

const MAX_MATCHES: usize = 65_536;

fn check_size(count: usize, bytes: usize) -> Result<(), ToolError> {
    if count > MAX_MATCHES || bytes > EDIT_BYTES {
        return Err(ToolError::failed(
            "too many matches or replacement exceeds 64 MiB; narrow the edit",
        ));
    }
    Ok(())
}

pub(crate) struct Found {
    pub start: usize,
    pub end: usize,
    pub old: String,
    pub new: String,
    pub approximate: bool,
}

pub(crate) fn find(
    buffer: &str,
    old: &str,
    new: &str,
    crlf: bool,
) -> Result<Vec<Found>, ToolError> {
    if old.is_empty() {
        return Ok(Vec::new());
    }

    let as_written = if crlf { to_crlf(new) } else { new.to_string() };
    if let Some(found) = occurrences(buffer, old, &as_written, false)? {
        return Ok(found);
    }
    for convert in [to_crlf as fn(&str) -> String, to_lf] {
        let candidate = convert(old);
        if candidate != old
            && let Some(found) = occurrences(buffer, &candidate, &convert(new), false)?
        {
            return Ok(found);
        }
    }

    let lines = lines_of(buffer);
    let want = lines_wanted(old);
    if want.is_empty() || want.len() > lines.len() {
        return Ok(Vec::new());
    }
    let by_lines = |strategy: Strategy| line_runs(buffer, &lines, &want, new, crlf, strategy);
    for strategy in [
        Strategy::LineTrimmed,
        Strategy::WhitespaceNormalized,
        Strategy::IndentationFlexible,
    ] {
        if let Some(found) = by_lines(strategy)? {
            return Ok(found);
        }
    }

    let unescaped = unescape(old);
    if unescaped != old
        && let Some(found) = occurrences(buffer, &unescaped, &unescape(new), true)?
    {
        return Ok(found);
    }
    let trimmed = old.trim();
    if trimmed != old
        && !trimmed.is_empty()
        && let Some(found) = occurrences(buffer, trimmed, new, true)?
    {
        return Ok(found);
    }
    Ok(by_lines(Strategy::ContextAware)?.unwrap_or_default())
}

pub(crate) fn closest(buffer: &str, old: &str) -> Option<(usize, Vec<String>)> {
    let want = lines_wanted(old);
    let lines = lines_of(buffer);
    if want.is_empty() || want.len() > lines.len() {
        return None;
    }
    let mut best: Option<(usize, usize)> = None;
    for index in 0..=lines.len() - want.len() {
        let alike = lines[index..index + want.len()]
            .iter()
            .zip(&want)
            .filter(|(line, wanted)| line.text.trim() == wanted.trim())
            .count();
        if best.is_none_or(|(most, _)| alike > most) {
            best = Some((alike, index));
        }
    }
    let (alike, index) = best?;
    (alike > 0 && alike * 2 >= want.len()).then(|| {
        (
            index + 1,
            lines[index..index + want.len()]
                .iter()
                .map(|line| line.text.to_string())
                .collect(),
        )
    })
}

fn occurrences(
    buffer: &str,
    text: &str,
    new: &str,
    approximate: bool,
) -> Result<Option<Vec<Found>>, ToolError> {
    let count = buffer.matches(text).count();
    if count == 0 {
        return Ok(None);
    }
    let kept = buffer.len() - count * text.len();
    check_size(count, kept.saturating_add(count.saturating_mul(new.len())))?;
    let found = buffer
        .match_indices(text)
        .map(|(start, old)| Found {
            start,
            end: start + old.len(),
            old: old.to_string(),
            new: new.to_string(),
            approximate,
        })
        .collect();
    Ok(Some(found))
}

struct Line<'a> {
    start: usize,
    end: usize,
    text: &'a str,
}

fn lines_of(buffer: &str) -> Vec<Line<'_>> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut push = |start: usize, mut end: usize| {
        if end > start && buffer.as_bytes()[end - 1] == b'\r' {
            end -= 1;
        }
        lines.push(Line {
            start,
            end,
            text: &buffer[start..end],
        });
    };
    for offset in buffer.match_indices('\n').map(|(offset, _)| offset) {
        push(start, offset);
        start = offset + 1;
    }
    if start < buffer.len() {
        push(start, buffer.len());
    }
    lines
}

fn lines_wanted(old: &str) -> Vec<String> {
    let old = to_lf(old);
    let body = old.strip_suffix('\n').unwrap_or(&old);
    body.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect()
}

#[derive(Clone, Copy)]
enum Strategy {
    LineTrimmed,
    WhitespaceNormalized,
    IndentationFlexible,
    ContextAware,
}

impl Strategy {
    fn matches(self, block: &[Line<'_>], want: &[String]) -> bool {
        let same = |a: &str, b: &str| match self {
            Self::LineTrimmed | Self::ContextAware => a.trim() == b.trim(),
            Self::WhitespaceNormalized => normalize_whitespace(a) == normalize_whitespace(b),
            Self::IndentationFlexible => false,
        };
        match self {
            Self::ContextAware => {
                const LEAST: usize = 4;
                const MOST: usize = 5;
                if want.len() < 3 {
                    return false;
                }
                let last = want.len() - 1;
                if !same(block[0].text, &want[0]) || !same(block[last].text, &want[last]) {
                    return false;
                }
                let mut alike = 0;
                let mut counted = 0;
                for (line, wanted) in block[1..last].iter().zip(&want[1..last]) {
                    if line.text.trim().is_empty() && wanted.trim().is_empty() {
                        continue;
                    }
                    counted += 1;
                    alike += usize::from(same(line.text, wanted));
                }
                counted == 0 || alike * MOST >= counted * LEAST
            }
            Self::IndentationFlexible => {
                let found: Vec<&str> = block.iter().map(|line| line.text).collect();
                dedent(&found) == dedent(want)
            }
            _ => block
                .iter()
                .zip(want)
                .all(|(line, wanted)| same(line.text, wanted)),
        }
    }
}

fn line_runs(
    buffer: &str,
    lines: &[Line<'_>],
    want: &[String],
    new: &str,
    crlf: bool,
    strategy: Strategy,
) -> Result<Option<Vec<Found>>, ToolError> {
    let mut found = Vec::new();
    let mut bytes = 0;
    let mut previous_end = 0;
    for index in 0..=lines.len() - want.len() {
        let block = &lines[index..index + want.len()];
        if !strategy.matches(block, want) {
            continue;
        }
        let start = block[0].start;
        let end = block[want.len() - 1].end;
        if start < previous_end {
            return Err(ToolError::failed("overlapping matches; narrow the edit"));
        }
        let matched: Vec<&str> = block.iter().map(|line| line.text).collect();

        let new = to_lf(new);
        let body = if matches!(buffer.as_bytes().get(end), Some(b'\n' | b'\r')) {
            new.strip_suffix('\n').unwrap_or(&new)
        } else {
            &new
        };
        let body = reindent(&matched, want, body)?;
        let new = if crlf { to_crlf(&body) } else { body };
        bytes += start - previous_end + new.len();
        check_size(found.len() + 1, bytes)?;
        previous_end = end;
        found.push(Found {
            start,
            end,
            old: buffer[start..end].to_string(),
            new,
            approximate: true,
        });
    }
    check_size(found.len(), bytes + buffer.len() - previous_end)?;
    Ok((!found.is_empty()).then_some(found))
}

fn dedent<S: AsRef<str>>(lines: &[S]) -> Vec<String> {
    let common = lines
        .iter()
        .map(AsRef::as_ref)
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    lines
        .iter()
        .map(AsRef::as_ref)
        .map(|line| {
            if line.trim().is_empty() {
                line.to_string()
            } else {
                line[line.floor_char_boundary(common)..].to_string()
            }
        })
        .collect()
}

fn normalize_whitespace(text: &str) -> String {
    const SPACES: [char; 17] = [
        '\u{85}', '\u{a0}', '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}',
        '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200a}', '\u{2028}',
        '\u{2029}', '\u{3000}',
    ];
    let mut out = String::with_capacity(text.len());
    let mut spaced = false;
    for char in text.chars() {
        if char.is_whitespace() || SPACES.contains(&char) {
            spaced = true;
            continue;
        }
        if spaced && !out.is_empty() {
            out.push(' ');
        }
        spaced = false;
        out.push(char);
    }
    out
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(char) = chars.next() {
        if char != '\\' {
            out.push(char);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(other @ ('\'' | '"' | '`' | '\\' | '$')) => out.push(other),
            Some('\n') => out.push('\n'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn indent_of(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

fn indent_drift(matched: &[&str], want: &[String]) -> Option<Vec<(String, String)>> {
    let paired = matched.len() == want.len();
    let mut drift: Vec<(String, String)> = Vec::new();
    let mut forgave = false;
    for (found, wanted) in matched.iter().zip(want) {
        let same_line = paired || found.trim() == wanted.trim();
        if !same_line || found.trim().is_empty() || wanted.trim().is_empty() {
            continue;
        }
        let (model, file) = (indent_of(wanted), indent_of(found));
        if drift.iter().any(|(seen, _)| seen == model) {
            continue;
        }
        drift.push((model.to_string(), file.to_string()));
        forgave |= model != file;
    }
    forgave.then_some(drift)
}

fn rebase(drift: &[(String, String)], indent: &str) -> String {
    if let Some((_, file)) = drift.iter().find(|(model, _)| model == indent) {
        return file.clone();
    }
    let deepest = drift
        .iter()
        .filter(|(model, _)| indent.starts_with(model.as_str()) && model.len() < indent.len())
        .max_by_key(|(model, _)| model.len());
    match deepest {
        Some((model, file)) => format!("{file}{}", &indent[model.len()..]),
        None => indent.to_string(),
    }
}

fn written_in_file_frame(drift: &[(String, String)], replacement: &[&str]) -> bool {
    let mut model_indents: Vec<&str> = drift.iter().map(|(model, _)| model.as_str()).collect();
    model_indents.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    let file_columns: Vec<&str> = drift.iter().map(|(_, file)| file.as_str()).collect();

    let model_base = model_indents.first().copied();
    let file_base = drift
        .iter()
        .find(|(model, _)| Some(model.as_str()) == model_base)
        .map(|(_, file)| file.as_str());

    let mut every_column_known = true;
    let mut replacement_base: Option<&str> = None;
    for line in replacement {
        if line.trim().is_empty() {
            continue;
        }
        let indent = indent_of(line);
        every_column_known &= file_columns.contains(&indent);
        if replacement_base.is_none_or(|base| indent.len() < base.len()) {
            replacement_base = Some(indent);
        }
    }
    every_column_known
        || (replacement_base == file_base && file_base.is_some() && file_base != model_base)
}

fn reindent(matched: &[&str], want: &[String], replacement: &str) -> Result<String, ToolError> {
    let Some(drift) = indent_drift(matched, want) else {
        return Ok(replacement.to_string());
    };
    let lines: Vec<&str> = replacement.split('\n').collect();
    if written_in_file_frame(&drift, &lines) {
        return Ok(replacement.to_string());
    }
    let mut out = String::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        if line.trim().is_empty() {
            check_size(1, out.len() + line.len())?;
            out.push_str(line);
        } else {
            let indent = indent_of(line);
            let adjusted = rebase(&drift, indent);
            let body = &line[indent.len()..];
            check_size(1, out.len() + adjusted.len() + body.len())?;
            out.push_str(&adjusted);
            out.push_str(body);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(buffer: &str, old: &str, new: &str, crlf: bool) -> Vec<Found> {
        super::find(buffer, old, new, crlf).unwrap()
    }

    fn texts(found: &[Found]) -> Vec<(&str, &str)> {
        found
            .iter()
            .map(|f| (f.old.as_str(), f.new.as_str()))
            .collect()
    }

    #[test]
    fn an_exact_match_is_never_displaced() {
        let buffer = "one\n  one\n";
        let found = find(buffer, "one", "two", false);
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|f| !f.approximate));
        assert_eq!(texts(&found), [("one", "two"), ("one", "two")]);
    }

    #[test]
    fn a_match_forgives_lost_indentation_and_restores_it() {
        let buffer = "fn main() {\n    let x = 1;\n}\n";
        let found = find(buffer, "let x = 1;   ", "let x = 2;", false);
        assert_eq!(found.len(), 1);
        assert!(found[0].approximate);
        assert_eq!(found[0].old, "    let x = 1;");
        assert_eq!(found[0].new, "    let x = 2;");
        assert_eq!((found[0].start, found[0].end), (12, 26));

        let found = find(buffer, "        let x = 1;", "        let x = 2;", false);
        assert_eq!(found[0].old, "    let x = 1;");
        assert_eq!(found[0].new, "    let x = 2;");
    }

    #[test]
    fn a_replacement_written_in_the_file_frame_is_left_alone() {
        let buffer = "fn main() {\n    let x = 1;\n}\n";

        let found = find(buffer, "let x = 1;", "    let x = 2;", false);
        assert_eq!(found[0].new, "    let x = 2;");
    }

    #[test]
    fn a_nested_block_keeps_its_shape() {
        let buffer = "if a {\n        if b {\n            c();\n        }\n}\n";
        let old = "if b {\n    c();\n}";
        let new = "if b {\n    d();\n    e();\n}";
        let found = find(buffer, old, new, false);
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].new,
            "        if b {\n            d();\n            e();\n        }"
        );
    }

    #[test]
    fn whitespace_inside_a_line_is_forgiven() {
        let buffer = "let x = 1;\n";
        let found = find(buffer, "let  x  =  1;", "let x = 2;", false);
        assert_eq!(texts(&found), [("let x = 1;", "let x = 2;")]);
    }

    #[test]
    fn a_whole_block_at_another_indentation_is_found() {
        let buffer = "fn main() {\n    if a {\n        b();\n    }\n}\n";
        let old = "  if a {\n      b();\n  }";
        let found = find(buffer, old, "  if a {\n      c();\n  }", false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].new, "    if a {\n        c();\n    }");
    }

    #[test]
    fn escaped_characters_are_read_as_written() {
        let buffer = "one\ttwo\n";
        let found = find(buffer, "one\\ttwo", "one\\tthree", false);
        assert_eq!(texts(&found), [("one\ttwo", "one\tthree")]);

        assert!(find(buffer, "one\\qtwo", "x", false).is_empty());
    }

    #[test]
    fn a_blank_line_at_either_end_is_forgiven() {
        let buffer = "one\ntwo\nthree\n";
        let found = find(buffer, "\n  two\n", "2", false);
        assert_eq!(texts(&found), [("two", "2")]);
    }

    #[test]
    fn a_block_remembered_almost_right_is_found() {
        let buffer = "a\nb\nc\nd\ne\nf\ng\n";
        let found = find(buffer, "a\nb\nc\nX\ne\nf\ng", "a\nb\nc\nD\ne\nf\ng", false);
        assert_eq!(found.len(), 1);
        assert!(found[0].approximate);
        assert_eq!(found[0].new, "a\nb\nc\nD\ne\nf\ng");

        assert!(find(buffer, "a\nb\nX\nY\ne\nf\ng", "z", false).is_empty());
        assert!(find(buffer, "a\nX\n", "z", false).is_empty());
    }

    #[test]
    fn a_replacement_that_ends_a_line_does_not_add_one() {
        let buffer = "one\n  two\n";
        let found = find(buffer, "one\ntwo", "1\n2\n", false);
        assert_eq!(texts(&found), [("one\n  two", "1\n2")]);

        let found = find("one\ntwo", "one\ntwo   ", "1\n2\n", false);
        assert_eq!(texts(&found), [("one\ntwo", "1\n2\n")]);
    }

    #[test]
    fn the_file_keeps_its_line_endings() {
        let buffer = "one\r\ntwo\r\n";
        let found = find(buffer, "two   ", "2\n3\n", true);
        assert_eq!(texts(&found), [("two", "2\r\n3")]);
    }

    #[test]
    fn the_closest_block_is_shown_only_when_it_is_alike() {
        let buffer = "one\ntwo\nthree\n";
        assert_eq!(closest(buffer, "missing"), None);
        let (first, lines) = closest(buffer, "two\nthreee").unwrap();
        assert_eq!(
            (first, lines),
            (2, vec!["two".to_string(), "three".to_string()])
        );
        assert_eq!(closest(buffer, "one\ntwo\nthree\nfour"), None);
    }

    #[test]
    fn a_line_is_its_text_without_its_terminator() {
        let lines = lines_of("a\r\nb\n\nc");
        let texts: Vec<&str> = lines.iter().map(|line| line.text).collect();
        assert_eq!(texts, ["a", "b", "", "c"]);
        assert_eq!((lines[3].start, lines[3].end), (6, 7));
        assert_eq!(lines_wanted("x\ny\n"), ["x", "y"]);
        assert_eq!(lines_wanted("x\ny"), ["x", "y"]);
    }
}
