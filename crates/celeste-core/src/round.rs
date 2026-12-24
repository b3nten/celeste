//! What a request made of a conversation has to satisfy.
//!
//! This is not storage. It is the one structural rule a model provider is
//! strict about: the assistant's message may ask for any number of tool calls,
//! and the very next message must answer every one of them, by id, before the
//! conversation continues. Break it and the request is rejected — usually with
//! an error that says nothing about which call was left hanging.
//!
//! The rule is the loop's, not a transcript's: only the code that appends the
//! calls and their answers can keep it, and only at the moment it builds a
//! request can it be checked. So these are free functions over a slice of
//! messages rather than methods on a type that owns them, and they work whether
//! the messages are owned, shared or borrowed.

use std::borrow::Borrow;

use crate::message::Message;
use crate::tools::{ToolCall, ToolOutput, ToolResult, ToolStatus};

/// What is wrong with the sequence a request would carry.
///
/// `at` is the position in the slice, which is all the identity a message needs
/// once nothing edits one: it is enough to point a person at the message when
/// the loop reports the bug it just caught.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Broken {
    #[error("the call {call} asked for by message {at} has no answer")]
    Unanswered { at: usize, call: String },
    #[error("message {at} answers the call {call}, which nothing before it asked for")]
    Orphaned { at: usize, call: String },
}

/// Whether a request built from these messages is one a provider accepts.
///
/// A conversation that ends on a call the loop has not answered yet is not
/// broken — that is a round in flight — so call this at a boundary, not
/// mid-round.
pub fn check<M: Borrow<Message>>(messages: &[M]) -> Result<(), Broken> {
    let mut outstanding: Vec<(usize, String)> = Vec::new();
    for (at, message) in messages.iter().enumerate() {
        let message = message.borrow();
        // A second round cannot start before the first is answered: whatever
        // comes next would be stacked behind calls with no answers.
        if message.is_tool_use() && !outstanding.is_empty() {
            let (at, call) = outstanding.remove(0);
            return Err(Broken::Unanswered { at, call });
        }
        if message.is_tool_use() {
            for call in message.tool_calls() {
                outstanding.push((at, call.id.clone()));
            }
        }
        for result in message.tool_results() {
            let Some(position) = outstanding.iter().position(|(_, id)| *id == result.id) else {
                return Err(Broken::Orphaned {
                    at,
                    call: result.id.clone(),
                });
            };
            outstanding.remove(position);
        }
    }
    match outstanding.into_iter().next() {
        Some((at, call)) => Err(Broken::Unanswered { at, call }),
        None => Ok(()),
    }
}

/// The calls that nothing has answered yet, in the order they were made.
///
/// What a cancelled or failed round needs: every one of these still has to be
/// answered before the conversation can go on, and a fabricated answer is
/// better than a request no provider will take.
pub fn unanswered<M: Borrow<Message>>(messages: &[M]) -> Vec<ToolCall> {
    let mut outstanding: Vec<ToolCall> = Vec::new();
    for message in messages {
        let message = message.borrow();
        if message.is_tool_use() {
            outstanding = message.tool_calls().cloned().collect();
        }
        for result in message.tool_results() {
            outstanding.retain(|call| call.id != result.id);
        }
    }
    outstanding
}

/// Messages that close out calls an interrupted writer left unanswered.
///
/// The transcript may contain such a prefix after a crash, because entries are
/// appended as they happen instead of batching tool calls with their answers.
/// Before a request is built, append these cancelled answers so the provider
/// sees a complete exchange.
pub fn repair<M: Borrow<Message>>(messages: &[M]) -> Vec<Message> {
    let calls = unanswered(messages);
    if calls.is_empty() {
        return Vec::new();
    }
    let results = calls
        .into_iter()
        .map(|call| ToolResult {
            id: call.id,
            tool: call.name,
            status: ToolStatus::Cancelled,
            output: ToolOutput::text("interrupted before completion"),
            failure: None,
        })
        .collect();
    vec![Message::answers(results)]
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::tools::{ToolOutput, ToolResult};

    use crate::message::Message;

    use super::*;

    fn call(id: &str) -> ToolCall {
        ToolCall::new(id, "read", serde_json::json!({"path": "a.txt"}))
    }

    fn answer(id: &str) -> ToolResult {
        ToolResult::ok(id, "read", ToolOutput::text(format!("{id} ok")))
    }

    /// A conversation with one answered round in the middle.
    fn answered() -> Vec<Message> {
        vec![
            Message::user("look at a.txt"),
            Message::tool_use(vec![call("c1"), call("c2")]),
            Message::answers(vec![answer("c1"), answer("c2")]),
            Message::assistant("it says hi"),
        ]
    }

    #[test]
    fn an_answered_conversation_is_one_a_provider_accepts() {
        assert_eq!(check(&answered()), Ok(()));
    }

    #[test]
    fn a_call_with_no_answer_is_reported_with_the_message_that_made_it() {
        let mut messages = answered();
        messages.remove(2);
        assert_eq!(
            check(&messages),
            Err(Broken::Unanswered {
                at: 1,
                call: "c1".to_string()
            })
        );
    }

    #[test]
    fn an_answer_to_a_call_nobody_made_is_reported() {
        let messages = vec![Message::user("go"), Message::answers(vec![answer("zz")])];
        assert_eq!(
            check(&messages),
            Err(Broken::Orphaned {
                at: 1,
                call: "zz".to_string()
            })
        );
    }

    #[test]
    fn a_round_answers_every_call_of_its_message_or_it_is_not_a_round() {
        let mut messages = answered();
        messages.remove(2);
        messages.insert(2, Message::answers(vec![answer("c1")]));
        assert!(check(&messages).is_err(), "c2 was left hanging");

        messages.insert(3, Message::answers(vec![answer("c2")]));
        assert_eq!(check(&messages), Ok(()));
    }

    #[test]
    fn a_second_round_before_the_first_is_answered_is_broken() {
        let messages = vec![
            Message::tool_use(vec![call("c1")]),
            Message::tool_use(vec![call("c2")]),
        ];
        assert!(matches!(check(&messages), Err(Broken::Unanswered { .. })));
    }

    #[test]
    fn repair_closes_only_the_calls_left_unanswered() {
        let mut messages = answered();
        messages.remove(2);
        messages.insert(2, Message::answers(vec![answer("c1")]));
        let repaired = repair(&messages);
        assert_eq!(repaired.len(), 1);
        assert_eq!(
            repaired[0]
                .tool_results()
                .map(|result| (result.id.as_str(), result.status))
                .collect::<Vec<_>>(),
            [("c2", ToolStatus::Cancelled)]
        );
        let mut complete = messages;
        complete.extend(repaired);
        assert_eq!(check(&complete), Ok(()));
        assert!(repair(&complete).is_empty());
    }

    #[test]
    fn what_is_outstanding_is_what_nothing_has_answered() {
        let mut messages: Vec<Message> = Vec::new();
        assert!(unanswered(&messages).is_empty());
        messages.push(Message::tool_use(vec![call("c1"), call("c2")]));
        assert_eq!(unanswered(&messages).len(), 2);
        messages.push(Message::answers(vec![answer("c1")]));
        assert_eq!(unanswered(&messages)[0].id, "c2");
        messages.push(Message::answers(vec![answer("c2")]));
        assert!(unanswered(&messages).is_empty());
    }

    #[test]
    fn shared_and_owned_messages_read_the_same() {
        let shared: Vec<Arc<Message>> = answered().into_iter().map(Arc::new).collect();
        assert_eq!(check(&shared), Ok(()));
        let borrowed: Vec<&Message> = shared.iter().map(|m| m.as_ref()).collect();
        assert_eq!(check(&borrowed), Ok(()));
        assert!(unanswered(&shared).is_empty());
    }
}
