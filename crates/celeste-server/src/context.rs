//! What the model is told about its own session.
//!
//! One kind of block, sent twice. `<environment>` is rendered once into the
//! system prompt when a thread opens, so the model starts out knowing the time
//! and who it is. The same block, refreshed, is put in the opening request of
//! a turn when something in it has moved on since the last time the model was
//! told. Neither copy is committed to the transcript.

use std::{
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use celeste_agent::ContextSource;

pub(crate) struct Context {
    /// The block that goes at the end of the system prompt: the session as
    /// the model first sees it. Kept as text, never re-derived, so a later
    /// change cannot rewrite what the system prompt said.
    environment: String,
    /// What the model was last told, so a fact is repeated only when it moved.
    seen: Mutex<Seen>,
}

#[derive(Clone, PartialEq, Eq)]
struct Seen {
    time: String,
    model: String,
}

impl Context {
    /// `model` must be the identity the driver will report, or the first turn
    /// would announce a model the system prompt already named.
    pub fn new(model: String) -> Self {
        Self::new_at(model, clock())
    }

    /// Split out so a test can hold the clock still.
    fn new_at(model: String, time: String) -> Self {
        let seen = Seen { time, model };
        let environment = block("environment", &seen.lines(None));
        Self {
            environment,
            seen: Mutex::new(seen),
        }
    }

    /// The system prompt: the persona, any preloaded instructions, then the
    /// state of the session. The environment block always comes last, whatever
    /// the other sections say, because it is fact about the session rather
    /// than part of anyone's voice.
    pub fn system(&self, persona: &str, instructions: &str) -> String {
        let mut blocks = Vec::new();
        let persona = persona.trim_end();
        if !persona.is_empty() {
            blocks.push(persona);
        }
        let instructions = instructions.trim();
        if !instructions.is_empty() {
            blocks.push(instructions);
        }
        blocks.push(&self.environment);
        blocks.join("\n\n")
    }

    /// Split out so a test can hold the clock still.
    fn refresh_at(&self, model: &str, time: String) -> String {
        let mut seen = self.seen.lock().unwrap();
        let now = Seen {
            time,
            model: model.to_owned(),
        };
        // Same minute and same model: the model already knows all of it, and
        // saying so again only costs tokens.
        if now == *seen {
            return String::new();
        }
        let block = block("environment", &now.lines(Some(&seen)));
        *seen = now;
        block
    }
}

impl ContextSource for Context {
    fn refresh(&self, model: &str) -> String {
        self.refresh_at(model, clock())
    }
}

impl Seen {
    /// The lines to send. `last` is what the model was told before, or `None`
    /// when rendering the system prompt, which names everything it knows.
    fn lines(&self, last: Option<&Seen>) -> Vec<String> {
        let mut lines = vec![format!("Current time: {}", self.time)];
        if last.is_none_or(|last| last.model != self.model) {
            lines.push(format!("Model: {}", self.model));
        }
        lines
    }
}

fn block(tag: &str, lines: &[String]) -> String {
    format!("<{tag}>\n{}\n</{tag}>", lines.join("\n"))
}

/// The clock as `YYYY-MM-DD HH:MM UTC`.
///
/// Written out rather than taken from a date crate: this is the only place
/// celeste needs a calendar, and UTC has no zone rules to get wrong.
fn clock() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    utc(seconds)
}

fn utc(seconds: u64) -> String {
    let minutes = seconds / 60;
    let (year, month, day) = date(minutes / (60 * 24));
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        minutes / 60 % 24,
        minutes % 60
    )
}

/// Days since 1970-01-01 to a civil date, by Howard Hinnant's algorithm.
fn date(days: u64) -> (i64, u64, u64) {
    let shifted = days as i64 + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era as i64 + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: &str = "2025-12-15 14:03 UTC";

    fn context(model: &str) -> Context {
        Context::new_at(model.to_owned(), AT.to_owned())
    }

    #[test]
    fn the_clock_is_utc_to_the_minute() {
        assert_eq!(utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc(1_700_000_000), "2023-11-14 22:13 UTC");
        // A leap day, so the month arithmetic is exercised past February.
        assert_eq!(utc(1_709_164_800), "2024-02-29 00:00 UTC");
    }

    #[test]
    fn the_system_prompt_names_the_time_and_the_model() {
        let system = context("mock/main").system("Be brief.", "");
        assert_eq!(
            system,
            format!(
                "Be brief.\n\n<environment>\nCurrent time: {AT}\nModel: mock/main\n</environment>"
            )
        );
    }

    #[test]
    fn instructions_sit_between_the_persona_and_the_environment() {
        let system = context("mock/main").system(
            "Be brief.",
            "<project_instructions>\nFollow these.\n</project_instructions>",
        );
        assert_eq!(
            system,
            format!(
                "Be brief.\n\n<project_instructions>\nFollow these.\n</project_instructions>\n\n<environment>\nCurrent time: {AT}\nModel: mock/main\n</environment>"
            )
        );
    }

    #[test]
    fn a_blank_persona_leaves_the_environment_block_alone() {
        let system = context("mock/main").system("", "");
        assert!(system.starts_with("<environment>\n"), "{system}");
        assert!(system.ends_with("</environment>"), "{system}");
    }

    #[test]
    fn an_unchanged_minute_says_nothing() {
        // The system prompt already named the model.
        let context = context("mock/main");
        assert_eq!(context.refresh_at("mock/main", AT.to_owned()), "");
    }

    #[test]
    fn the_clock_is_the_only_line_when_only_the_clock_moved() {
        let context = context("mock/main");
        let block = context.refresh_at("mock/main", "2025-12-15 14:04 UTC".to_owned());
        assert_eq!(
            block,
            "<environment>\nCurrent time: 2025-12-15 14:04 UTC\n</environment>"
        );
        assert_eq!(
            context.refresh_at("mock/main", "2025-12-15 14:04 UTC".to_owned()),
            ""
        );
    }

    #[test]
    fn a_changed_model_is_reported_once() {
        let context = context("mock/main");
        let block = context.refresh_at("other/second", AT.to_owned());
        assert_eq!(
            block,
            format!("<environment>\nCurrent time: {AT}\nModel: other/second\n</environment>")
        );
        assert_eq!(context.refresh_at("other/second", AT.to_owned()), "");
    }
}
