//! What has been sent and is waiting for its answer, and what was already answered.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use super::registry::Effect;
use super::state::MessageHandle;
use crate::types::{Duration, Id, Timestamp};

/// How many identifiers are remembered in each direction, and how many messages may stay
/// unanswered past their deadline. A peer that answers nothing cannot grow the ledger.
const REMEMBERED: usize = 256;

/// One message the ledger is waiting on.
#[derive(Debug)]
pub(super) struct Outstanding {
    pub handle: MessageHandle,
    /// What to take back if the peer refuses it.
    pub effect: Effect,
    sent_at: Timestamp,
    /// When to report it as unanswered; `None` once that has happened.
    deadline: Option<Timestamp>,
}

impl Outstanding {
    pub fn latency(&self, now: Timestamp) -> Duration {
        now.saturating_duration_since(self.sent_at)
    }
}

/// Tracks acknowledgements in both directions.
///
/// A ledger rather than an `await`: a peer that never answers produces an event, not a
/// stalled task. That is the deadlock `[s2-json #22]` describes, designed out.
///
/// A message whose deadline has passed stays, because its answer may only be late. The
/// peer has acted on it by then, so dropping the answer would leave the two sides in
/// different states.
#[derive(Debug, Default)]
pub(super) struct Ledger {
    outstanding: Vec<Outstanding>,
    /// Identifiers this side sent and the peer accepted.
    sent: Ring,
    /// Identifiers the peer sent and this side accepted. **Only** those: a message
    /// refused with `TEMPORARY_ERROR` is to be sent again, and must then be read again.
    received: Ring,
}

#[derive(Debug, Default)]
struct Ring(VecDeque<Id>);

impl Ring {
    fn push(&mut self, id: Id) {
        if self.0.len() >= REMEMBERED {
            self.0.pop_front();
        }
        self.0.push_back(id);
    }
}

impl Ledger {
    /// Record a message that expects an answer. Sending one again after its deadline
    /// replaces the first attempt and keeps what that one is to restore.
    pub fn sent(
        &mut self,
        handle: MessageHandle,
        effect: Effect,
        sent_at: Timestamp,
        deadline: Timestamp,
    ) {
        let effect = match self.position(handle.id) {
            Some(i) => self.outstanding.remove(i).effect,
            None => effect,
        };
        if self.outstanding.len() >= REMEMBERED
            && let Some(late) = self.outstanding.iter().position(|o| o.deadline.is_none())
        {
            self.outstanding.remove(late);
        }
        self.outstanding.push(Outstanding {
            handle,
            effect,
            sent_at,
            deadline: Some(deadline),
        });
    }

    /// Take the message an acknowledgement answers. `None` for one never sent.
    pub fn settle(&mut self, subject: Id, accepted: bool) -> Option<Outstanding> {
        let entry = self.position(subject).map(|i| self.outstanding.remove(i))?;
        if accepted {
            self.sent.push(subject);
        }
        Some(entry)
    }

    /// Hand what a refused message would have restored to the message that replaced it.
    /// Gives it back when nothing outstanding did.
    pub fn inherit(&mut self, refused: Id, effect: Effect) -> Option<Effect> {
        let heir = self.outstanding.iter_mut().find(|o| match &o.effect {
            Effect::Published(Some(previous)) => previous.id() == Some(refused),
            _ => false,
        });
        match heir {
            Some(heir) => {
                heir.effect = effect;
                None
            }
            None => Some(effect),
        }
    }

    /// Everything whose deadline has just passed. Each is reported once.
    pub fn expire(&mut self, now: Timestamp) -> Vec<MessageHandle> {
        self.outstanding
            .iter_mut()
            .filter(|o| o.deadline.is_some_and(|at| at <= now))
            .map(|o| {
                o.deadline = None;
                o.handle
            })
            .collect()
    }

    /// The earliest deadline still ahead.
    pub fn next_deadline(&self) -> Option<Timestamp> {
        self.outstanding.iter().filter_map(|o| o.deadline).min()
    }

    /// How many messages are waiting, late ones not counted.
    pub fn waiting(&self) -> usize {
        self.outstanding
            .iter()
            .filter(|o| o.deadline.is_some())
            .count()
    }

    /// Whether this identifier must not be sent (again): it is waiting for its answer, or
    /// the peer accepted it.
    pub fn is_spent(&self, id: Id) -> bool {
        self.sent.0.contains(&id)
            || self
                .outstanding
                .iter()
                .any(|o| o.handle.id == id && o.deadline.is_some())
    }

    /// Whether this identifier went unanswered, so that sending it again is a retry.
    pub fn is_late(&self, id: Id) -> bool {
        self.outstanding
            .iter()
            .any(|o| o.handle.id == id && o.deadline.is_none())
    }

    /// Remember an inbound message that was accepted.
    pub fn accepted(&mut self, id: Id) {
        self.received.push(id);
    }

    /// Whether an inbound message was accepted before.
    pub fn has_accepted(&self, id: Id) -> bool {
        self.received.0.contains(&id)
    }

    fn position(&self, id: Id) -> Option<usize> {
        self.outstanding.iter().position(|o| o.handle.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::MessageKind;
    use alloc::vec;

    fn at(second: i64) -> Timestamp {
        Timestamp::from_unix(1_700_000_000 + second, 0)
    }

    fn sent(ledger: &mut Ledger, id: &'static str) -> MessageHandle {
        let handle = MessageHandle {
            id: Id::new_const(id),
            kind: MessageKind::FrbcStorageStatus,
        };
        ledger.sent(handle, Effect::None, at(0), at(5));
        handle
    }

    #[test]
    fn an_answer_is_matched_once_and_timed() {
        let mut ledger = Ledger::default();
        let handle = sent(&mut ledger, "m1");
        assert_eq!(ledger.waiting(), 1);
        assert!(ledger.is_spent(handle.id));

        let entry = ledger.settle(handle.id, true).unwrap();
        assert_eq!(entry.handle, handle);
        assert_eq!(entry.latency(at(2)), Duration::from_secs(2));
        assert!(ledger.settle(handle.id, true).is_none());
        assert!(ledger.is_spent(handle.id), "accepted: not to be sent again");
    }

    #[test]
    fn a_late_answer_still_finds_what_it_answers() {
        let mut ledger = Ledger::default();
        let handle = sent(&mut ledger, "m1");
        assert_eq!(ledger.next_deadline(), Some(at(5)));
        assert!(ledger.expire(at(4)).is_empty());
        assert_eq!(ledger.expire(at(5)), vec![handle]);
        assert!(ledger.expire(at(9)).is_empty(), "reported once");
        assert_eq!(ledger.next_deadline(), None);
        assert_eq!(ledger.waiting(), 0);
        assert!(ledger.is_late(handle.id));
        assert!(!ledger.is_spent(handle.id), "it may be sent again");
        assert!(ledger.settle(handle.id, true).is_some());
    }

    #[test]
    fn a_refused_message_may_be_sent_again() {
        let mut ledger = Ledger::default();
        let handle = sent(&mut ledger, "m1");
        ledger.settle(handle.id, false).unwrap();
        assert!(!ledger.is_spent(handle.id));
    }

    #[test]
    fn a_peer_that_answers_nothing_does_not_grow_the_ledger() {
        let mut ledger = Ledger::default();
        for i in 0..REMEMBERED * 2 {
            let id = Id::parse(&alloc::format!("m{i}")).unwrap();
            let kind = MessageKind::FrbcStorageStatus;
            ledger.sent(MessageHandle { id, kind }, Effect::None, at(0), at(5));
            let _ = ledger.expire(at(5));
        }
        assert_eq!(ledger.outstanding.len(), REMEMBERED);
    }

    #[test]
    fn the_memory_of_accepted_messages_is_bounded() {
        let mut ledger = Ledger::default();
        ledger.accepted(Id::new_const("first"));
        for i in 0..REMEMBERED {
            ledger.accepted(Id::parse(&alloc::format!("m{i}")).unwrap());
        }
        assert!(!ledger.has_accepted(Id::new_const("first")));
        assert!(ledger.has_accepted(Id::new_const("m0")));
    }
}
