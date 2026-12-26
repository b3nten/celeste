//! Speech-only projection of streamed model text. Keep the current token until
//! whitespace so network boundaries cannot change how a URL or unit is read.
//! The caller caps the raw turn at 16 KiB. This is not a Markdown parser.
#[derive(Default)]
pub(super) struct Renderer {
    token: String,
    fenced: bool,
    line_start: bool,
    emitted: bool,
}

impl Renderer {
    pub fn push(&mut self, delta: &str) -> String {
        let mut out = String::new();
        for c in delta.chars() {
            if !c.is_whitespace() {
                self.token.push(c);
                continue;
            }
            self.emit(&mut out);
            if c == '\n' {
                self.line_start = true;
            }
            if self.emitted && !self.fenced {
                out.push(c);
            }
        }
        out
    }

    pub fn finish(mut self) -> String {
        let mut out = String::new();
        self.emit(&mut out);
        out
    }

    fn emit(&mut self, out: &mut String) {
        if self.token.is_empty() {
            return;
        }
        let token = std::mem::take(&mut self.token);
        let at_start = !self.emitted || self.line_start;
        self.line_start = false;
        if self.fenced {
            if token.contains("```") {
                self.fenced = false;
            }
            return;
        }
        let spoken = if let Some(rest) = token.strip_prefix("```") {
            self.fenced = !rest.contains("```");
            "Code is in the transcript.".to_owned()
        } else if at_start
            && matches!(
                token.as_str(),
                "-" | "*" | "+" | ">" | "#" | "##" | "###" | "####" | "•"
            )
        {
            return;
        } else {
            render_token(&token)
        };
        if spoken.is_empty() {
            return;
        }
        out.push_str(&spoken);
        if self.fenced {
            out.push(' ');
        }
        self.emitted = true;
    }
}

fn render_token(token: &str) -> String {
    // Multi-word link labels can span several tokens. Drop the destination,
    // not the human-readable label, and preserve trailing sentence punctuation.
    let token = token.trim_start_matches("![").trim_start_matches('[');
    let link;
    let token = if let Some((label, target)) = token.split_once("](") {
        let suffix = target.rsplit_once(')').map_or("", |(_, tail)| tail);
        link = format!("{label}{suffix}");
        link.as_str()
    } else {
        token
    };
    let word = token.trim_end_matches(['.', ',', ';', ':', '!', '?']);
    let punctuation = &token[word.len()..];
    let bare = word.trim_matches(['`', '*']);
    let word = if bare.is_empty() { word } else { bare };
    let word = word.trim_start_matches("__").trim_end_matches("__");
    let url = word.trim_matches(['<', '>', '(', ')']);
    let spoken = if let Some((_, rest)) = url.split_once("://").filter(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    }) {
        // Do not read credentials, paths or query strings into the room.
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let host = authority
            .rsplit('@')
            .next()
            .unwrap_or_default()
            .split(':')
            .next()
            .unwrap_or_default();
        host.trim_start_matches("www.").replace('.', " dot ")
    } else {
        match word {
            "API" | "CPU" | "GPU" | "HTTP" | "HTTPS" | "SDK" | "TTS" | "STT" | "LLM" | "URL"
            | "USB" | "JSONL" => word
                .chars()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join(" "),
            "README.md" => "read me dot M D".into(),
            "celeste-server" => "Celeste server".into(),
            "celeste-client" => "Celeste client".into(),
            _ => measurement(word).unwrap_or_else(|| word.to_owned()),
        }
    };
    format!("{spoken}{punctuation}")
}

fn measurement(word: &str) -> Option<String> {
    let split = word.find(|c: char| !c.is_ascii_digit() && !matches!(c, '.' | ','))?;
    if split == 0 {
        return None;
    }
    let (number, suffix) = word.split_at(split);
    let (whole, frac) = number
        .split_once('.')
        .map_or((number, None), |(a, b)| (a, Some(b)));
    let mut groups = whole.split(',');
    let first = groups.next()?;
    if first.is_empty()
        || (whole.contains(',') && first.len() > 3)
        || groups.any(|g| g.len() != 3)
        || frac.is_some_and(|f| f.is_empty() || !f.bytes().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let number = number.replace(',', "");
    let unit = match suffix {
        "Hz" => "hertz",
        "kHz" => "kilohertz",
        "MHz" => "megahertz",
        "GHz" => "gigahertz",
        "%" => "percent",
        _ => {
            let unit = match suffix {
                "ms" => "millisecond",
                "s" => "second",
                "GB" => "gigabyte",
                "MB" => "megabyte",
                "KB" => "kilobyte",
                "kg" => "kilogram",
                "km" => "kilometer",
                _ => return None,
            };
            return Some(format!(
                "{number} {unit}{}",
                if number == "1" { "" } else { "s" }
            ));
        }
    };
    Some(format!("{number} {unit}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(source: &str, expected: &str) {
        // A provider can split markup, acronyms and decimal numbers anywhere.
        for split in source.char_indices().map(|(i, _)| i).chain([source.len()]) {
            let mut renderer = Renderer::default();
            let mut actual = renderer.push(&source[..split]);
            actual.push_str(&renderer.push(&source[split..]));
            actual.push_str(&renderer.finish());
            assert_eq!(actual, expected, "split {split}");
        }
    }
    #[test]
    fn technical_tokens_and_units() {
        check(
            "The **API** took `1,108ms` at 44.1kHz.",
            "The A P I took 1108 milliseconds at 44.1 kilohertz.",
        );
        check(
            "1s, 1.5GB and 20%.",
            "1 second, 1.5 gigabytes and 20 percent.",
        );
        check(
            "Try `celeste-server` or README.md.",
            "Try Celeste server or read me dot M D.",
        );
        check(
            "Use `HTTP` with **the SDK**.",
            "Use H T T P with the S D K.",
        );
        check("v1.4.2, 1.2.3s and 1,2ms", "v1.4.2, 1.2.3s and 1,2ms");
    }
    #[test]
    fn links_and_code_are_not_read_literally() {
        check(
            "See [Rust docs](https://doc.rust-lang.org/std/).",
            "See Rust docs.",
        );
        check(
            "Visit https://www.example.org/page?source=demo.",
            "Visit example dot org.",
        );
        check(
            "```rust\nfn main() {}\n```\nIt returns.",
            "Code is in the transcript. \nIt returns.",
        );
    }
    #[test]
    fn stream_keeps_natural_pauses_and_unicode() {
        let mut renderer = Renderer::default();
        let line = "Here’s the first sentence, ready to hear. ";
        assert_eq!(renderer.push(line), line);
        assert_eq!(renderer.push("44."), "");
        assert_eq!(renderer.push("1kHz "), "44.1 kilohertz ");
        assert_eq!(renderer.finish(), "");
    }
}
