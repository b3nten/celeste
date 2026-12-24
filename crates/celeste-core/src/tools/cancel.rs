use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// A flag a caller raises to stop tools that are running or about to.
///
/// Tokens nest: a call's token is a child of its round's, a round's of its
/// turn's, a turn's of its thread's. Cancelling a parent therefore stops
/// everything under it without anybody having to keep a list, and a child can
/// still be raised on its own — cancelling one round does not end the turn.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<Token>);

#[derive(Debug, Default)]
struct Token {
    raised: AtomicBool,
    /// Raised too, whenever this token is.
    parent: Option<CancelToken>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// A token that is raised when this one is, and can be raised on its own.
    pub fn child(&self) -> Self {
        Self(Arc::new(Token {
            raised: AtomicBool::new(false),
            parent: Some(self.clone()),
        }))
    }

    pub fn cancel(&self) {
        self.0.raised.store(true, Ordering::Relaxed);
    }

    /// Waits until this token, or any token above it, is raised.
    ///
    /// Polling rather than a notification channel, because a token is shared by
    /// value and a parent can be raised by a thread that has no idea this token
    /// exists. Twenty milliseconds is imperceptible to a person and far cheaper
    /// than a watcher on every link in the chain.
    pub async fn cancelled(&self) {
        while !self.is_cancelled() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Whether this token or any token above it has been raised.
    pub fn is_cancelled(&self) -> bool {
        let mut token = self;
        loop {
            if token.0.raised.load(Ordering::Relaxed) {
                return true;
            }
            match &token.0.parent {
                Some(parent) => token = parent,
                None => return false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_cancelled_when_the_one_above_it_is() {
        let thread = CancelToken::new();
        let turn = thread.child();
        let round = turn.child();
        let call = round.child();
        let sibling = turn.child();

        assert!(!call.is_cancelled());
        round.cancel();
        assert!(call.is_cancelled(), "a call stops when its round does");
        assert!(!turn.is_cancelled(), "a child does not cancel its parent");
        assert!(!sibling.is_cancelled(), "nor its siblings");

        turn.cancel();
        assert!(sibling.is_cancelled(), "everything under the turn goes");
        assert!(call.is_cancelled());
        assert!(!thread.is_cancelled());
    }
}
