/// Facts about the running session that change while it lives, such as the
/// clock, and that the model should not have to ask for.
///
/// By default the driver asks only at the start of a turn. Live data sources
/// can opt into refreshing after each tool round as well. Nothing a source says is committed to the transcript, so the
/// history stays exactly what the user and the model wrote, and no old copy of
/// the clock is left behind looking current.
pub trait ContextSource: Send + Sync {
    /// The block to add to this turn, or an empty string when the model
    /// already knows everything the source tracks. `model` is the identity of
    /// the model serving the turn, which can change while the thread lives.
    fn refresh(&self, model: &str) -> String;

    /// Mutable application data must be current even on a tool follow-up.
    fn every_round(&self) -> bool {
        false
    }
}
