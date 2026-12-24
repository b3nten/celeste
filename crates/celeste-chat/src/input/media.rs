//! Image requests produced by composer input and the clipboard reader the app
//! runs in the background. The input layer never decodes or encodes image
//! bytes itself: it only names what should be loaded and turns a prepared
//! [`celeste_core::Attachment`] back into an inline placeholder.

use std::path::{Path, PathBuf};

use arboard::{Clipboard, ImageData};

/// What a background Ctrl-V load found on the clipboard.
pub(crate) enum ClipboardContent {
    /// Decoded RGBA pixels (8 bits per channel, row-major) from arboard.
    Image(ImageData<'static>),
    /// No usable image was present, so paste the clipboard text instead.
    Text(String),
}

/// Reads the clipboard for Ctrl-V.
///
/// Call this from a background task/blocking worker, not the render thread.
/// Image data wins when present; any failure (empty clipboard, unsupported
/// image flavour, malformed pixels) falls back to text.
pub(crate) fn read_clipboard() -> Option<ClipboardContent> {
    let mut clipboard = Clipboard::new().ok()?;
    if let Ok(image) = clipboard.get_image()
        && image.width > 0
        && image.height > 0
        && image
            .width
            .checked_mul(image.height)
            .and_then(|pixels| pixels.checked_mul(4))
            == Some(image.bytes.len())
    {
        return Some(ClipboardContent::Image(image));
    }
    clipboard.get_text().ok().map(ClipboardContent::Text)
}

/// Recognises a terminal drop/list of image paths.
///
/// Terminals deliver drops as a paste of shell-quoted paths: `/tmp/a.png`,
/// `/tmp/My\ Shot.png`, `'/tmp/My Shot.png'` or `"/tmp/My Shot.png"`. When
/// every token names an existing supported image file, returns the paths in
/// drop order. Any other text (including a mixed list, or a path that does
/// not exist / is not an image) returns `None` so it is pasted literally.
pub(crate) fn image_drop(text: &str) -> Option<Vec<PathBuf>> {
    // Large code/log pastes should not allocate a String per word.
    let text = text.trim();
    if text.len() > 64 * 1024 || !text.contains('.') {
        return None;
    }
    // Some terminals paste one absolute path with spaces unquoted.
    let raw = Path::new(text);
    if raw.is_absolute() && is_image_file(raw) {
        return Some(vec![raw.to_owned()]);
    }
    let words = shell_words(text)?;
    if words.is_empty() {
        return None;
    }
    let mut paths = Vec::with_capacity(words.len());
    for word in words {
        let path = path_from_token(&word)?;
        if !path.is_absolute() || !is_image_file(&path) {
            return None;
        }
        paths.push(path);
    }
    Some(paths)
}

fn is_image_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp"
            )
        })
        && path.is_file()
}

fn path_from_token(token: &str) -> Option<PathBuf> {
    if let Some(rest) = token.strip_prefix("file://") {
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        if !rest.starts_with('/') {
            return None;
        }
        return Some(PathBuf::from(percent_decode(rest)?));
    }
    if let Some(rest) = token.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return Some(PathBuf::from(home).join(rest));
    }
    (!token.is_empty()).then(|| PathBuf::from(token))
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            decoded.push((hex(high)? << 4) | hex(low)?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn hex(byte: u8) -> Option<u8> {
    Some(match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => return None,
    })
}

/// Splits shell-quoted words while keeping backslashes that do not escape
/// whitespace or a quote, so Windows paths inside double quotes survive.
fn shell_words(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    word.push(ch);
                }
            }
            Some(delimiter) => {
                if ch == delimiter {
                    quote = None;
                } else if ch == '\\' {
                    push_escape(&mut chars, &mut word);
                } else {
                    word.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    started = true;
                }
                '\\' => {
                    started = true;
                    push_escape(&mut chars, &mut word);
                }
                ch if ch.is_whitespace() => {
                    if started {
                        words.push(std::mem::take(&mut word));
                        started = false;
                    }
                }
                ch => {
                    started = true;
                    word.push(ch);
                }
            },
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        words.push(word);
    }
    Some(words)
}

fn push_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, word: &mut String) {
    match chars.peek().copied() {
        Some(next) if next.is_whitespace() || matches!(next, '\\' | '\'' | '"') => {
            chars.next();
            word.push(next);
        }
        _ => word.push('\\'),
    }
}
