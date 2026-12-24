use ratatui::{style::Color, text::Span};

use crate::theme::{accent, dim, ink, mint, secondary};

#[derive(Clone, Copy, PartialEq)]
enum Language {
    Rust,
    JavaScript,
    TypeScript,
    Python,
    Shell,
    Json,
    Go,
    Generic,
    Plain,
}

impl Language {
    fn from_label(label: &str) -> Self {
        match label.to_ascii_lowercase().as_str() {
            "rust" | "rs" => Self::Rust,
            "javascript" | "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "typescript" | "ts" | "tsx" => Self::TypeScript,
            "python" | "py" | "python3" => Self::Python,
            "sh" | "bash" | "zsh" | "shell" => Self::Shell,
            "json" | "jsonc" => Self::Json,
            "go" | "golang" => Self::Go,
            "text" | "txt" | "plaintext" => Self::Plain,
            _ => Self::Generic,
        }
    }

    fn keyword(self, word: &str) -> bool {
        let keywords: &[&str] = match self {
            Self::Rust => &[
                "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else",
                "enum", "extern", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod",
                "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super",
                "trait", "type", "unsafe", "use", "where", "while", "yield",
            ],
            Self::TypeScript if Self::JavaScript.keyword(word) => return true,
            Self::TypeScript => &[
                "as",
                "declare",
                "enum",
                "implements",
                "interface",
                "keyof",
                "namespace",
                "private",
                "protected",
                "public",
                "readonly",
                "satisfies",
                "type",
                "unknown",
            ],
            Self::JavaScript => &[
                "async",
                "await",
                "break",
                "case",
                "catch",
                "class",
                "const",
                "continue",
                "debugger",
                "default",
                "delete",
                "do",
                "else",
                "export",
                "extends",
                "finally",
                "for",
                "from",
                "function",
                "get",
                "if",
                "import",
                "in",
                "instanceof",
                "let",
                "new",
                "of",
                "return",
                "set",
                "static",
                "super",
                "switch",
                "this",
                "throw",
                "try",
                "typeof",
                "var",
                "void",
                "while",
                "with",
                "yield",
            ],
            Self::Python => &[
                "and", "as", "assert", "async", "await", "break", "case", "class", "continue",
                "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if",
                "import", "in", "is", "lambda", "match", "nonlocal", "not", "or", "pass", "raise",
                "return", "try", "while", "with", "yield",
            ],
            Self::Shell => &[
                "break", "case", "continue", "do", "done", "elif", "else", "esac", "export", "fi",
                "for", "function", "if", "in", "local", "return", "select", "then", "until",
                "while",
            ],
            Self::Go => &[
                "break",
                "case",
                "chan",
                "const",
                "continue",
                "default",
                "defer",
                "else",
                "fallthrough",
                "for",
                "func",
                "go",
                "goto",
                "if",
                "import",
                "interface",
                "map",
                "package",
                "range",
                "return",
                "select",
                "struct",
                "switch",
                "type",
                "var",
            ],
            Self::Generic => &[
                "break", "case", "class", "const", "continue", "else", "for", "function", "if",
                "import", "let", "new", "return", "struct", "switch", "var", "while",
            ],
            Self::Json | Self::Plain => return false,
        };
        keywords.contains(&word)
    }

    fn token(self, source: &str) -> (usize, Color) {
        if self == Self::Plain {
            return (source.len(), ink());
        }
        let first = source.chars().next().unwrap();
        let hash_comments = matches!(self, Self::Python | Self::Shell | Self::Generic);
        let slash_comments = !matches!(self, Self::Python | Self::Shell);
        if (hash_comments && first == '#') || (slash_comments && source.starts_with("//")) {
            return (source.find('\n').unwrap_or(source.len()), dim());
        }
        if slash_comments && source.starts_with("/*") {
            return (
                source[2..].find("*/").map_or(source.len(), |end| end + 4),
                dim(),
            );
        }
        if self == Self::Rust {
            if let Some(rest) = source.strip_prefix('r') {
                let hashes = rest.len() - rest.trim_start_matches('#').len();
                if let Some(body) = rest[hashes..].strip_prefix('"') {
                    let delimiter = format!("\"{}", &rest[..hashes]);
                    let length = body
                        .find(&delimiter)
                        .map_or(source.len(), |end| end + 2 * hashes + 3);
                    return (length, mint());
                }
            }
            if first == '\'' && source[1..].starts_with(identifier) {
                let end = 1 + word_len(&source[1..]);
                if !source[end..].starts_with('\'') {
                    return (end, secondary());
                }
            }
        }
        if matches!(first, '"' | '\'' | '`') {
            let triple =
                self == Self::Python && (source.starts_with("\"\"\"") || source.starts_with("'''"));
            let delimiter = &source[..if triple { 3 } else { 1 }];
            let raw = (self == Self::Go && first == '`') || (self == Self::Shell && first == '\'');
            let end = quoted_len(source, delimiter, raw);
            let key = self == Self::Json && source[end..].trim_start().starts_with(':');
            return (end, if key { secondary() } else { mint() });
        }
        if first.is_ascii_digit() {
            let end = source
                .find(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '.')
                .unwrap_or(source.len());
            return (end, accent());
        }
        if identifier(first) || first == '$' {
            let end = first.len_utf8() + word_len(&source[first.len_utf8()..]);
            let word = &source[..end];
            let color = if matches!(
                word,
                "true" | "false" | "null" | "nil" | "None" | "True" | "False" | "undefined"
            ) {
                accent()
            } else if self.keyword(word) {
                accent()
            } else if first == '$' || first.is_uppercase() || source[end..].starts_with(['(', '!'])
            {
                secondary()
            } else {
                ink()
            };
            return (end, color);
        }
        (first.len_utf8(), ink())
    }
}

fn identifier(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

fn word_len(source: &str) -> usize {
    source.find(|ch| !identifier(ch)).unwrap_or(source.len())
}

fn quoted_len(source: &str, delimiter: &str, raw: bool) -> usize {
    let mut chars = source[delimiter.len()..].char_indices();
    while let Some((offset, ch)) = chars.next() {
        if ch == '\\' && !raw {
            chars.next();
        } else if source[delimiter.len() + offset..].starts_with(delimiter) {
            return offset + 2 * delimiter.len();
        }
    }
    source.len()
}

pub fn spans<'a>(label: &str, mut source: &'a str) -> impl Iterator<Item = Span<'a>> {
    let language = Language::from_label(label);
    std::iter::from_fn(move || {
        if source.is_empty() {
            return None;
        }
        let (length, color) = language.token(source);
        let (token, rest) = source.split_at(length);
        source = rest;
        Some(Span::styled(token, color))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_language_presets_and_preserves_source() {
        for (label, source, expected, color) in [
            ("rs", "fn main() {}", "fn", accent()),
            ("JS", "const name = `hi`;", "`hi`", mint()),
            ("tsx", "interface Props {}", "interface", accent()),
            ("py", "def f(): # ok", "# ok", dim()),
            ("bash", "echo \"#hi\" $HOME", "$HOME", secondary()),
            ("json", "{\"x\": 42}", "\"x\"", secondary()),
            ("go", "func main() {}", "func", accent()),
            ("unknown", "π = 3.14", "3.14", accent()),
            ("text", "if true", "if true", ink()),
        ] {
            let tokens: Vec<_> = spans(label, source).collect();
            assert!(
                tokens
                    .iter()
                    .any(|span| span.content == expected && span.style.fg == Some(color)),
                "{label}"
            );
            assert_eq!(
                tokens
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>(),
                source
            );
        }
    }

    #[test]
    fn keeps_multiline_and_partial_tokens_intact() {
        for (label, token, color) in [
            ("rust", "'static", secondary()),
            ("rust", "'界'", mint()),
            ("rust", "r##\"a\"#b\"##", mint()),
            ("rust", "/* a\n b */", dim()),
            ("js", "\"a\\\"//b\"", mint()),
            ("python", "'''a\nb'''", mint()),
            ("go", "`a\\`", mint()),
            ("json", "\"unfinished\\", mint()),
        ] {
            assert_eq!(
                spans(label, token).collect::<Vec<_>>(),
                [Span::styled(token, color)]
            );
        }
    }
}
