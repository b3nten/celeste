//! Start synthesis at a natural pause, then use longer passages during playback.

const FIRST_MIN: usize = 32;
const FIRST_MAX: usize = 84;
const MAX_CHARS: usize = 180;

#[derive(Debug, Default)]
pub struct Chunker {
    pending: String,
    started: bool,
}

impl Chunker {
    pub fn push(&mut self, delta: &str) -> Vec<String> {
        self.pending.push_str(if self.pending.is_empty() {
            delta.trim_start()
        } else {
            delta
        });
        let mut chunks = Vec::new();
        while let Some(end) = boundary(&self.pending, !self.started) {
            let chunk = self.pending[..end].trim();
            if !chunk.is_empty() {
                chunks.push(chunk.to_owned());
                self.started = true;
            }
            self.pending.drain(..end);
            let leading = self.pending.len() - self.pending.trim_start().len();
            self.pending.drain(..leading);
        }
        chunks
    }

    /// Called at the end of a reply or before a tool call.
    pub fn finish(self) -> Vec<String> {
        let text = self.pending.trim();
        if text.is_empty() {
            Vec::new()
        } else {
            vec![text.to_owned()]
        }
    }
}

fn boundary(text: &str, first: bool) -> Option<usize> {
    let max = if first { FIRST_MAX } else { MAX_CHARS };
    let min = if first { FIRST_MIN } else { max / 2 };
    let limit = text.char_indices().nth(max).map(|(byte, _)| byte);
    if !first && limit.is_none() {
        return None;
    }
    // Wait for whitespace after punctuation, including across token boundaries.
    // Avoid synthesizing a short greeting or acknowledgement on its own.
    let mut sentence = None;
    let mut clause = None;
    let mut space = None;
    for (index, (byte, ch)) in text.char_indices().take(max + 1).enumerate() {
        if !ch.is_whitespace() || byte == 0 {
            continue;
        }
        if !first || index >= min {
            space = Some(byte);
        }
        if index < min {
            continue;
        }
        let before = text[..byte]
            .trim_end()
            .trim_end_matches(['"', '\'', '”', '’', ')', ']']);
        if first && before.split_whitespace().nth(3).is_none() {
            continue;
        }
        if ch == '\n' || before.ends_with(['.', '!', '?', '…']) {
            if first {
                return Some(byte);
            }
            sentence = Some(byte);
        } else if before.ends_with([',', ';', ':', '—']) {
            if first {
                return Some(byte);
            }
            clause = Some(byte);
        }
    }
    limit.map(|end| sentence.or(clause).or(space).unwrap_or(end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greeting_stays_with_short_reply() {
        let mut chunks = Chunker::default();
        assert!(chunks.push("Hello! ").is_empty());
        assert!(chunks.push("How can I help you today?").is_empty());
        assert_eq!(chunks.finish(), ["Hello! How can I help you today?"]);
    }

    #[test]
    fn chocolate_opener_starts_early_without_clipping_sure() {
        let mut chunks = Chunker::default();
        assert!(chunks.push("Sure. ").is_empty());
        assert!(
            chunks
                .push("The simplest way is to start from store-bought cocoa and cocoa butter.")
                .is_empty()
        );
        assert_eq!(
            chunks.push("\n\nMelt about"),
            ["Sure. The simplest way is to start from store-bought cocoa and cocoa butter."]
        );
        assert!(
            chunks
                .push(" 100 grams of cocoa butter gently, then stir in cocoa powder. ")
                .is_empty()
        );
        assert_eq!(
            chunks.finish(),
            ["Melt about 100 grams of cocoa butter gently, then stir in cocoa powder."]
        );
    }

    #[test]
    fn first_clause_can_start_playback_before_the_sentence_ends() {
        let mut chunks = Chunker::default();
        assert_eq!(
            chunks.push("If you want to start from actual cacao beans, it takes more work."),
            ["If you want to start from actual cacao beans,"]
        );
        assert_eq!(chunks.finish(), ["it takes more work."]);
    }

    #[test]
    fn long_replies_prefer_sentences_regardless_of_delta_boundaries() {
        let first = "Sure! Here's how I would approach it.";
        let next = format!("{}the end.", "further along ".repeat(11));
        let text = format!("{first} {next} {}", "Then more, and more. ".repeat(20));
        let mut whole = Chunker::default();
        let mut expected = whole.push(&text);
        assert_eq!(expected[0], first);
        assert_eq!(expected[1], next);
        expected.extend(whole.finish());
        let mut split = Chunker::default();
        let mut actual = Vec::new();
        for ch in text.chars() {
            actual.extend(split.push(&ch.to_string()));
        }
        actual.extend(split.finish());
        assert_eq!(actual, expected);
        assert_eq!(actual.join(" "), text.trim());
    }

    #[test]
    fn long_unbroken_unicode_is_bounded_and_lossless() {
        let text = "語".repeat(MAX_CHARS * 2 + 1);
        let mut chunks = Chunker::default();
        let mut parts = chunks.push(&text);
        parts.extend(chunks.finish());
        assert_eq!(parts.concat(), text);
        assert!(parts.iter().all(|part| part.chars().count() <= MAX_CHARS));
        assert!(Chunker::default().finish().is_empty());
    }
}
