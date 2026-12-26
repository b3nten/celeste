//! Speech-to-viseme planner ported from the Ada web demo (`avatar_demos/ada.html`).
//!
//! The JS demo spells words into a small set of mouth shapes, then lays those
//! shapes out on a timeline with pauses at punctuation. This module is a
//! faithful, dependency-light port of that logic so the Bevy avatar can mouth
//! text without a browser. Everything here is pure Rust: no Bevy, no I/O.
//!
//! * [`sounds`] maps one word to a sequence of mouth-shape names.
//! * [`plan`] tokenizes a line and produces timed [`Word`]s plus a total.
//! * [`SHAPES`] holds the shape parameter vectors (the JS `V`) and [`LEN`] the
//!   durations (the JS `LEN`); [`MOUTH_SHAPE_NAMES`] lists the names in table order.

use unicode_normalization::UnicodeNormalization;

/// Mouth-shape names in the same order as [`SHAPES`] and [`LEN`].
pub const MOUTH_SHAPE_NAMES: [&str; 17] = [
    "rest", "PP", "FF", "TH", "DD", "KK", "CH", "SS", "RR", "AA", "AE", "EH", "IH", "EE", "OH",
    "OO", "UH",
];

/// Alias of [`MOUTH_SHAPE_NAMES`], kept for the original port's naming.
pub const MOUTH_SHAPES: [&str; 17] = MOUTH_SHAPE_NAMES;

/// The demo's `V`: mouth-shape parameter vectors
/// `[jaw, wide, round, press, tuck, teeth, tongue]`, in [`MOUTH_SHAPE_NAMES`]
/// order. Includes `rest`.
pub const SHAPES: [(&str, [f32; 7]); 17] = [
    ("rest", [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ("PP", [0.02, -0.05, 0.1, 1.0, 0.0, 0.0, 0.0]),
    ("FF", [0.13, 0.12, 0.0, 0.0, 1.0, 1.0, 0.0]),
    ("TH", [0.24, 0.1, 0.0, 0.0, 0.0, 0.7, 1.0]),
    ("DD", [0.25, 0.12, 0.0, 0.0, 0.0, 0.8, 0.55]),
    ("KK", [0.32, 0.1, 0.0, 0.0, 0.0, 0.4, 0.2]),
    ("CH", [0.2, -0.1, 0.65, 0.0, 0.0, 1.0, 0.0]),
    ("SS", [0.13, 0.45, 0.0, 0.0, 0.0, 1.0, 0.0]),
    ("RR", [0.24, -0.1, 0.55, 0.0, 0.0, 0.4, 0.2]),
    ("AA", [0.95, 0.1, 0.0, 0.0, 0.0, 0.6, 0.3]),
    ("AE", [0.68, 0.5, 0.0, 0.0, 0.0, 0.8, 0.3]),
    ("EH", [0.48, 0.4, 0.0, 0.0, 0.0, 0.7, 0.3]),
    ("IH", [0.32, 0.42, 0.0, 0.0, 0.0, 0.7, 0.2]),
    ("EE", [0.22, 0.95, 0.0, 0.0, 0.0, 1.0, 0.1]),
    ("OH", [0.6, -0.2, 0.75, 0.0, 0.0, 0.1, 0.1]),
    ("OO", [0.28, -0.35, 1.0, 0.0, 0.0, 0.0, 0.0]),
    ("UH", [0.45, 0.08, 0.1, 0.0, 0.0, 0.4, 0.3]),
];

/// The demo's `LEN`: how long each shape is held when speaking, in seconds,
/// in [`MOUTH_SHAPE_NAMES`] order.
pub const LEN: [(&str, f32); 17] = [
    ("rest", 0.12),
    ("PP", 0.085),
    ("FF", 0.095),
    ("TH", 0.085),
    ("DD", 0.065),
    ("KK", 0.07),
    ("CH", 0.10),
    ("SS", 0.095),
    ("RR", 0.075),
    ("AA", 0.15),
    ("AE", 0.14),
    ("EH", 0.12),
    ("IH", 0.10),
    ("EE", 0.14),
    ("OH", 0.15),
    ("OO", 0.14),
    ("UH", 0.10),
];

/// Parameter vector for a mouth shape name.
///
/// # Panics
/// Panics on an unknown name; every name produced by [`sounds`] is an internal
/// constant from [`SHAPES`].
pub fn shape(name: &str) -> [f32; 7] {
    match SHAPES.iter().find(|(n, _)| *n == name) {
        Some((_, v)) => *v,
        None => panic!("unknown mouth shape: {name}"),
    }
}

/// Duration of a mouth shape name, in seconds.
///
/// # Panics
/// Panics on an unknown name, like [`shape`].
pub fn shape_len(name: &str) -> f32 {
    match LEN.iter().find(|(n, _)| *n == name) {
        Some((_, l)) => *l,
        None => panic!("unknown mouth shape: {name}"),
    }
}

/// Digit names used when a word contains digits (the demo's `DIG`).
const DIG: [&str; 10] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
];

/// Hand-tuned dictionary of common English words (the demo's `WORDS`, verbatim).
const WORDS: &[(&str, &str)] = &[
    ("i", "AA EE"),
    ("i'm", "AA EE PP"),
    ("i'll", "AA EE DD"),
    ("my", "PP AA EE"),
    ("by", "PP AA EE"),
    ("why", "OO AA EE"),
    ("fly", "FF DD AA EE"),
    ("a", "UH"),
    ("you", "EE OO"),
    ("your", "EE OH RR"),
    ("are", "AA RR"),
    ("of", "UH FF"),
    ("to", "DD OO"),
    ("do", "DD OO"),
    ("who", "OO"),
    ("two", "DD OO"),
    ("one", "OO UH DD"),
    ("was", "OO UH SS"),
    ("were", "OO RR"),
    ("what", "OO UH DD"),
    ("have", "AE FF"),
    ("he", "EE"),
    ("she", "CH EE"),
    ("me", "PP EE"),
    ("we", "OO EE"),
    ("be", "PP EE"),
    ("the", "TH UH"),
    ("they", "TH EH EE"),
    ("there", "TH EH RR"),
    ("hello", "EH DD OH OO"),
    ("no", "DD OH OO"),
    ("so", "SS OH OO"),
    ("go", "KK OH OO"),
    ("said", "SS EH DD"),
    ("some", "SS UH PP"),
    ("come", "KK UH PP"),
    ("here", "EE RR"),
    ("eyes", "AA EE SS"),
    ("could", "KK OO DD"),
    ("would", "OO OO DD"),
    ("should", "CH OO DD"),
    ("love", "DD UH FF"),
    ("give", "KK IH FF"),
    ("live", "DD IH FF"),
    ("ada", "EH EE DD UH"),
];

/// Spelling-to-sound rules (the demo's `RULES`, verbatim and in the same order,
/// longest/most specific first). A trailing `$` anchors the match at the end of
/// the word.
const RULES: &[(&str, &str)] = &[
    ("tion", "CH UH DD"),
    ("sion", "CH UH DD"),
    ("ought", "AA DD"),
    ("aught", "AA DD"),
    ("ough", "OH"),
    ("eigh", "EH IH DD"),
    ("igh", "AA EE"),
    ("tch", "CH"),
    ("sch", "SS KK"),
    ("the$", "TH UH"),
    ("th", "TH"),
    ("sh", "CH"),
    ("ch", "CH"),
    ("ph", "FF"),
    ("wh", "OO"),
    ("ck", "KK"),
    ("ng", "KK"),
    ("kn", "DD"),
    ("wr", "RR"),
    ("qu", "KK OO"),
    ("gh", ""),
    ("oo", "OO"),
    ("ou", "AA OO"),
    ("ow", "OH OO"),
    ("oy", "OH EE"),
    ("oi", "OH EE"),
    ("oa", "OH OO"),
    ("ew", "OO"),
    ("ue", "OO"),
    ("ee", "EE"),
    ("ea", "EE"),
    ("ie", "EE"),
    ("ei", "EE"),
    ("ey$", "EE"),
    ("ai", "EH EE"),
    ("ay", "EH EE"),
    ("au", "AA"),
    ("aw", "AA"),
    ("er", "RR"),
    ("ir", "RR"),
    ("ur", "RR"),
    ("ar", "AA RR"),
    ("or", "OH RR"),
    ("le$", "DD UH DD"),
    ("ed$", "DD"),
    ("es$", "SS"),
    ("a", "AE"),
    ("e", "EH"),
    ("i", "IH"),
    ("o", "OH"),
    ("u", "UH"),
    ("y$", "EE"),
    ("y", "IH"),
    ("b", "PP"),
    ("p", "PP"),
    ("m", "PP"),
    ("f", "FF"),
    ("v", "FF"),
    ("d", "DD"),
    ("t", "DD"),
    ("n", "DD"),
    ("l", "DD"),
    ("s", "SS"),
    ("z", "SS"),
    ("c", "KK"),
    ("k", "KK"),
    ("g", "KK"),
    ("x", "KK SS"),
    ("j", "CH"),
    ("r", "RR"),
    ("w", "OO"),
    ("h", ""),
];

/// One spoken word in a [`Plan`].
#[derive(Clone, Debug)]
pub struct Word {
    /// UTF-8 byte offset of the word's first byte in the original text.
    pub at: usize,
    /// UTF-8 byte offset one past the word's last byte (exclusive).
    pub end: usize,
    /// Start time in the plan, in seconds.
    pub t: f32,
    /// Duration of the spoken sounds (sum of shape lengths), in seconds.
    pub d: f32,
    /// `(offset within the word, shape name)` for each shape, in order.
    pub seq: Vec<(f32, &'static str)>,
    /// `sounds.len() > 5`, as in the demo.
    pub big: bool,
    /// Whether punctuation followed this word.
    pub pause: bool,
}

/// A timed plan for a whole line of text.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub words: Vec<Word>,
    pub total: f32,
}

fn is_vowel(c: u8) -> bool {
    matches!(c, b'a' | b'e' | b'i' | b'o' | b'u')
}

fn is_cons(c: u8) -> bool {
    matches!(
        c,
        b'b' | b'c'
            | b'd'
            | b'f'
            | b'g'
            | b'k'
            | b'l'
            | b'm'
            | b'n'
            | b'p'
            | b'r'
            | b's'
            | b't'
            | b'v'
            | b'z'
    )
}

/// Split a space-separated shape spec like `"EH DD OH OO"` into its names.
fn split_shapes(spec: &'static str) -> impl Iterator<Item = &'static str> {
    spec.split(' ').filter(|s| !s.is_empty())
}

/// Spell a word into mouth shapes, ported from the demo's `sounds`.
///
/// Lowercases, treats curly apostrophes as straight ones, expands digits into
/// their spoken names (dropping any non-digits in such a word), consults the
/// [`WORDS`] dictionary, then falls back to letter rules with a silent-`e`
/// heuristic. Always returns at least one shape (`["UH"]` when nothing matches).
pub fn sounds(word: &str) -> Vec<&'static str> {
    let w = word.to_lowercase().replace('’', "'");

    // Any word containing a digit is spelled from its digits alone.
    if w.chars().any(|c| c.is_ascii_digit()) {
        let mut out = Vec::new();
        for c in w.chars() {
            if c.is_ascii_digit() {
                out.extend(sounds(DIG[(c as u8 - b'0') as usize]));
            }
        }
        return out;
    }

    // Strip leading/trailing apostrophes, then try the dictionary.
    let w = w.trim_matches('\'');
    if let Some((_, spec)) = WORDS.iter().find(|(k, _)| *k == w) {
        return split_shapes(spec).collect();
    }

    // NFD-normalize and keep only ASCII letters, as the JS `normalize('NFD').replace(/[^a-z]/g,'')`.
    let w: String = w.nfd().filter(|c| c.is_ascii_lowercase()).collect();
    let b = w.as_bytes();

    // Silent e: `^(.*?)([aeiou])([bcdfgklmnprstvz])e(s?)$`
    // With the end anchor and the greedy `(s?)`, the tail length is fixed (vowel,
    // consonant, `e`, optional `s`), so the non-greedy prefix is simply
    // everything before the tail.
    let silent_e = if b.len() >= 4 && b[b.len() - 1] == b'e' {
        let (v, c) = (b[b.len() - 3], b[b.len() - 2]);
        (is_vowel(v) && is_cons(c)).then(|| (b.len() - 3, v, c, false))
    } else if b.len() >= 5 && b[b.len() - 1] == b's' && b[b.len() - 2] == b'e' {
        let (v, c) = (b[b.len() - 4], b[b.len() - 3]);
        (is_vowel(v) && is_cons(c)).then(|| (b.len() - 4, v, c, true))
    } else {
        None
    };

    if let Some((prefix_len, vowel, cons, plural)) = silent_e {
        let prefix = &w[..prefix_len];
        // The JS requires a non-empty prefix that does not itself end in a vowel.
        if !prefix.is_empty() && !is_vowel(b[prefix_len - 1]) {
            let vowel_spec = match vowel {
                b'a' => "EH EE",
                b'e' => "EE",
                b'i' => "AA EE",
                b'o' => "OH OO",
                b'u' => "OO",
                _ => unreachable!("checked by is_vowel"),
            };
            // The NUL keeps `$`-anchored rules from firing on the prefix, exactly
            // like the JS `sounds(long[1]+'\u0000')`.
            let mut out = sounds(&format!("{prefix}\0"));
            out.extend(split_shapes(vowel_spec));
            let mut tail = String::new();
            tail.push(cons as char);
            if plural {
                tail.push('s');
            }
            out.extend(sounds(&tail));
            return out;
        }
    }

    let mut out: Vec<&'static str> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let mut hit = false;
        for &(rule, spec) in RULES {
            let (pat, anchored) = match rule.strip_suffix('$') {
                Some(p) => (p, true),
                None => (rule, false),
            };
            if b[i..].starts_with(pat.as_bytes()) && (!anchored || i + pat.len() == b.len()) {
                for x in split_shapes(spec) {
                    if out.last().copied() != Some(x) {
                        out.push(x);
                    }
                }
                i += pat.len();
                hit = true;
                break;
            }
        }
        if !hit {
            i += 1;
        }
    }

    if out.is_empty() {
        out.push("UH");
    }
    out
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '’' || c == '\''
}

fn is_sentence_punct(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | '…')
}

fn is_clause_punct(c: char) -> bool {
    matches!(c, ',' | ';' | ':' | '—' | '–')
}

/// Tokenize a line and time its mouth shapes, ported from the demo's `plan`.
///
/// Tokens are runs of letters/numbers/apostrophes, runs of sentence punctuation
/// (`.!?…`, adding 0.42 s), and runs of clause punctuation (`,;:—–`, adding
/// 0.2 s). Punctuation marks the previous word's `pause`; each word advances
/// the clock by its spoken duration plus 0.035 s.
pub fn plan(text: &str) -> Plan {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut words: Vec<Word> = Vec::new();
    let mut t: f32 = 0.0;
    let mut p = 0;

    while p < chars.len() {
        let c = chars[p].1;
        if is_word_char(c) {
            let start = p;
            while p < chars.len() && is_word_char(chars[p].1) {
                p += 1;
            }
            let at = chars[start].0;
            let end = chars.get(p).map_or(text.len(), |&(i, _)| i);
            let token = &text[at..end];

            // A token of bare apostrophes has no letter/number; the JS test
            // `!/[\p{L}\p{N}]/u.test(m[0])` sends it down the punctuation path.
            if !token.chars().any(|c| c.is_alphanumeric()) {
                t += 0.2;
                if let Some(w) = words.last_mut() {
                    w.pause = true;
                }
                continue;
            }

            let s = sounds(token);
            let mut seq = Vec::with_capacity(s.len());
            let mut d: f32 = 0.0;
            for &v in &s {
                seq.push((d, v));
                d += shape_len(v);
            }
            words.push(Word {
                at,
                end,
                t,
                d,
                seq,
                big: s.len() > 5,
                pause: false,
            });
            t += d + 0.035;
        } else if is_sentence_punct(c) {
            while p < chars.len() && is_sentence_punct(chars[p].1) {
                p += 1;
            }
            t += 0.42;
            if let Some(w) = words.last_mut() {
                w.pause = true;
            }
        } else if is_clause_punct(c) {
            while p < chars.len() && is_clause_punct(chars[p].1) {
                p += 1;
            }
            t += 0.2;
            if let Some(w) = words.last_mut() {
                w.pause = true;
            }
        } else {
            p += 1;
        }
    }

    Plan { words, total: t }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(got: f32, want: f32) {
        assert!((got - want).abs() < 1e-5, "got {got}, want {want}");
    }

    fn check_seq(got: &[(f32, &str)], want: &[(f32, &str)]) {
        assert_eq!(
            got.len(),
            want.len(),
            "seq length: got {got:?}, want {want:?}"
        );
        for (g, w) in got.iter().zip(want) {
            close(g.0, w.0);
            assert_eq!(g.1, w.1);
        }
    }

    #[test]
    fn sounds_dictionary_words() {
        assert_eq!(sounds("ada"), ["EH", "EE", "DD", "UH"]);
        assert_eq!(sounds("Hello"), ["EH", "DD", "OH", "OO"]);
        assert_eq!(sounds("the"), ["TH", "UH"]);
        assert_eq!(sounds("I’m"), ["AA", "EE", "PP"]); // curly apostrophe
        assert_eq!(sounds("'the'"), ["TH", "UH"]); // outer apostrophes stripped
    }

    #[test]
    fn sounds_silent_e() {
        assert_eq!(sounds("name"), ["DD", "EH", "EE", "PP"]);
        assert_eq!(sounds("names"), ["DD", "EH", "EE", "PP", "SS"]);
        assert_eq!(sounds("rose"), ["RR", "OH", "OO", "SS"]);
        assert_eq!(sounds("these"), ["TH", "EE", "SS"]);
        assert_eq!(sounds("café"), ["KK", "EH", "EE", "FF"]); // NFD then a-z only
    }

    #[test]
    fn sounds_digits() {
        // Non-digits are dropped from any word containing a digit.
        assert_eq!(sounds("2nd"), ["DD", "OO"]);
        assert_eq!(sounds("10"), ["OO", "UH", "DD", "SS", "RR", "OH"]);
    }

    #[test]
    fn sounds_rules_and_fallback() {
        assert_eq!(sounds("world"), ["OO", "OH", "RR", "DD"]);
        assert_eq!(sounds("apple"), ["AE", "PP", "DD", "UH", "DD"]);
        assert_eq!(sounds("h"), ["UH"]); // nothing matched -> fallback
        assert_eq!(sounds("gh"), ["UH"]);
    }

    #[test]
    fn shapes_table_matches_names() {
        assert_eq!(SHAPES.len(), MOUTH_SHAPE_NAMES.len());
        assert_eq!(LEN.len(), MOUTH_SHAPE_NAMES.len());
        for (i, (name, params)) in SHAPES.iter().enumerate() {
            assert_eq!(*name, MOUTH_SHAPE_NAMES[i]);
            assert_eq!(*name, MOUTH_SHAPES[i]);
            assert_eq!(shape(name), *params);
            assert_eq!(LEN[i].0, *name);
            assert!(shape_len(name) > 0.0);
        }
        assert_eq!(SHAPES[0].0, "rest");
        // Every shape referenced by the dictionary and rules exists in the table.
        for spec in WORDS
            .iter()
            .map(|(_, v)| *v)
            .chain(RULES.iter().map(|(_, v)| *v))
        {
            for name in split_shapes(spec) {
                assert!(
                    SHAPES.iter().any(|(n, _)| *n == name),
                    "unknown shape {name}"
                );
                assert!(LEN.iter().any(|(n, _)| *n == name), "unknown shape {name}");
            }
        }
    }

    #[test]
    #[should_panic(expected = "unknown mouth shape: nope")]
    fn shape_unknown_panics() {
        let _ = shape("nope");
    }

    #[test]
    fn plan_sentence_totals_and_offsets() {
        let p = plan("Hello, world!");
        assert_eq!(p.words.len(), 2);

        let w0 = &p.words[0];
        assert_eq!((w0.at, w0.end), (0, 5));
        close(w0.t, 0.0);
        close(w0.d, 0.475); // EH .12 + DD .065 + OH .15 + OO .14
        check_seq(
            &w0.seq,
            &[(0.0, "EH"), (0.12, "DD"), (0.185, "OH"), (0.335, "OO")],
        );
        assert!(!w0.big);
        assert!(w0.pause); // comma

        let w1 = &p.words[1];
        assert_eq!((w1.at, w1.end), (7, 12));
        close(w1.t, 0.71); // .475 + .035 + .2
        close(w1.d, 0.43); // OO .14 + OH .15 + RR .075 + DD .065
        check_seq(
            &w1.seq,
            &[(0.0, "OO"), (0.14, "OH"), (0.29, "RR"), (0.365, "DD")],
        );
        assert!(!w1.big);
        assert!(w1.pause); // exclamation mark

        close(p.total, 1.595); // .71 + .43 + .035 + .42
    }

    #[test]
    fn plan_punctuation_runs_and_leading_punctuation() {
        // A run of sentence punctuation is one token and costs 0.42 once.
        let p = plan("Hi!?");
        assert_eq!(p.words.len(), 1);
        assert_eq!((p.words[0].at, p.words[0].end), (0, 2));
        close(p.words[0].d, 0.10); // IH
        assert!(p.words[0].pause);
        close(p.total, 0.10 + 0.035 + 0.42);

        // Punctuation before any word still advances the clock, without a pause flag.
        let p = plan(", hi");
        assert_eq!(p.words.len(), 1);
        assert_eq!((p.words[0].at, p.words[0].end), (2, 4));
        close(p.words[0].t, 0.2);
        assert!(!p.words[0].pause);
        close(p.total, 0.2 + 0.10 + 0.035);

        // A bare apostrophe token takes the punctuation path (+0.2).
        let p = plan("hi ' ok");
        assert_eq!(p.words.len(), 2);
        assert!(p.words[0].pause);
        close(p.words[1].t, 0.10 + 0.035 + 0.2);
        close(p.total, 0.10 + 0.035 + 0.2 + 0.22 + 0.035);
    }

    #[test]
    fn plan_unicode_offsets_are_bytes() {
        let p = plan("café, ok");
        assert_eq!(p.words.len(), 2);
        assert_eq!((p.words[0].at, p.words[0].end), (0, 5)); // é is two bytes
        check_seq(
            &p.words[0].seq,
            &[(0.0, "KK"), (0.07, "EH"), (0.19, "EE"), (0.33, "FF")],
        );
        assert!(p.words[0].pause);
        assert_eq!((p.words[1].at, p.words[1].end), (7, 9));
        close(p.words[1].t, 0.425 + 0.035 + 0.2);
        close(p.total, 0.425 + 0.035 + 0.2 + 0.22 + 0.035);
    }

    #[test]
    fn plan_big_flag_and_known_shapes() {
        let text = "Hello, world! Something 2nd — the café’s name? 10…";
        let p = plan(text);
        assert!(!p.words.is_empty());

        let something = p
            .words
            .iter()
            .find(|w| &text[w.at..w.end] == "Something")
            .unwrap();
        assert!(something.big); // 7 shapes > 5
        close(something.d, 0.705);
        check_seq(
            &something.seq,
            &[
                (0.0, "SS"),
                (0.095, "OH"),
                (0.245, "PP"),
                (0.33, "EH"),
                (0.45, "TH"),
                (0.535, "IH"),
                (0.635, "KK"),
            ],
        );

        for w in &p.words {
            for &(_, name) in &w.seq {
                assert!(
                    SHAPES.iter().any(|(n, _)| *n == name),
                    "unknown shape {name}"
                );
            }
            // seq offsets are non-decreasing and stay within the word's duration.
            let mut prev = 0.0;
            for &(off, _) in &w.seq {
                assert!(off >= prev, "seq offsets must increase");
                assert!(off < w.d, "seq offset must lie within d");
                prev = off;
            }
        }
    }
}
