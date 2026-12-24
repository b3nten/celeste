/// Facts about the running session that change while it lives, such as the
/// clock, and that the model should not have to ask for.
///
/// The driver asks once at the start of every turn and puts the answer in that
/// request only. Nothing a source says is committed to the transcript, so the
/// history stays exactly what the user and the model wrote, and no old copy of
/// the clock is left behind looking current.
pub trait ContextSource: Send + Sync {
    /// The block to add to this turn, or an empty string when the model
    /// already knows everything the source tracks. `model` is the identity of
    /// the model serving the turn, which can change while the thread lives.
    fn refresh(&self, model: &str) -> String;
}
