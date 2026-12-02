// Reading a handler's replies: which one wins, and which of them blocks a tool call.
//
// The dispatcher collects a reply per extension, and the rule for what to do with them is dpi's "last
// non-undefined reply wins". That rule is per reply kind, but it collapses to one question - "what did the
// last handler that had an opinion say?" - because a handler with no opinion returns
// [`ExtensionReply::None`], and an event accepts one kind of reply.
//
// This is one concept (reading a reply list) in its own file because both the session's tool hooks and its
// event dispatch need it, and because the rule deserves a doc comment rather than being inlined twice with
// slightly different behaviour.

use crate::extensions::ExtensionReply;

/// The last reply that was not [`ExtensionReply::None`], or `None` when every handler abstained.
#[must_use]
pub fn last_reply(replies: Vec<ExtensionReply>) -> ExtensionReply {
    replies
        .into_iter()
        .rev()
        .find(|reply| *reply != ExtensionReply::None)
        .unwrap_or(ExtensionReply::None)
}

/// The last reply that applies to `tag`, ignoring replies for other events.
///
/// A reply of the wrong shape is ignored rather than refused, which is the contract's rule: a handler's
/// return value is an offer, and an offer for an event that never asked for it changes nothing.
#[must_use]
pub fn last_reply_for(replies: Vec<ExtensionReply>, tag: &str) -> ExtensionReply {
    replies
        .into_iter()
        .rev()
        .find(|reply| *reply != ExtensionReply::None && reply.applies_to(tag))
        .unwrap_or(ExtensionReply::None)
}

/// Whether any reply cancels the operation, with the reason given.
///
/// `Some(reason)` means cancelled; the reason is itself optional, and `None` inside it is a refusal with no
/// explanation, which is different from "not cancelled" (`None` outside).
#[must_use]
pub fn cancellation(replies: &[ExtensionReply]) -> Option<Option<String>> {
    replies.iter().find_map(|reply| match reply {
        ExtensionReply::Cancel { reason } => Some(reason.clone()),
        _ => None,
    })
}

/// Whether any reply vetoes a turn boundary, with the reason given.
#[must_use]
pub fn veto(replies: &[ExtensionReply]) -> Option<Option<String>> {
    replies.iter().find_map(|reply| match reply {
        ExtensionReply::Veto { reason } => Some(reason.clone()),
        _ => None,
    })
}

/// Whether any reply blocks the tool call, and the veto.
#[must_use]
pub fn block(replies: &[ExtensionReply]) -> Option<crate::extensions::ToolCallVeto> {
    replies.iter().find_map(|reply| match reply {
        ExtensionReply::Block(veto) => Some(veto.clone()),
        _ => None,
    })
}

/// The project-trust answer, if a handler gave one, preferring the first decided answer.
///
/// First rather than last: a trust question is a decision, and the first extension that decided it has
/// answered for the session. A later "undecided" must not reopen a question another extension settled.
#[must_use]
pub fn trust_answer(replies: &[ExtensionReply]) -> Option<crate::extensions::TrustAnswer> {
    replies.iter().find_map(|reply| match reply {
        ExtensionReply::Trust(answer) if answer.is_decided() => Some(*answer),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_opinion_wins() {
        let replies = vec![
            ExtensionReply::None,
            ExtensionReply::Veto {
                reason: Some("first".to_owned()),
            },
            ExtensionReply::Veto { reason: None },
        ];
        assert_eq!(
            last_reply(replies.clone()),
            ExtensionReply::Veto { reason: None }
        );
        // A veto for a turn boundary is read by the boundary's caller; a reply for another event is skipped.
        assert_eq!(
            last_reply_for(vec![ExtensionReply::Messages(vec![])], "turn_end"),
            ExtensionReply::None
        );
        assert_eq!(
            veto(&replies),
            Some(Some("first".to_owned())),
            "the first veto's reason is reported, not the last one's silence"
        );
    }

    #[test]
    fn nobody_having_an_opinion_is_none() {
        assert_eq!(last_reply(vec![ExtensionReply::None]), ExtensionReply::None);
        assert_eq!(last_reply(Vec::new()), ExtensionReply::None);
        assert_eq!(cancellation(&[ExtensionReply::None]), None);
        assert_eq!(block(&[ExtensionReply::None]), None);
    }

    #[test]
    fn the_first_decided_trust_answer_wins() {
        let replies = vec![
            ExtensionReply::Trust(crate::extensions::TrustAnswer::Undecided),
            ExtensionReply::Trust(crate::extensions::TrustAnswer::No),
            ExtensionReply::Trust(crate::extensions::TrustAnswer::Yes),
        ];
        assert_eq!(
            trust_answer(&replies),
            Some(crate::extensions::TrustAnswer::No)
        );
        assert_eq!(
            trust_answer(&[ExtensionReply::Trust(
                crate::extensions::TrustAnswer::Undecided
            )]),
            None
        );
    }
}
