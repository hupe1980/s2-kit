//! Sans-I/O session engines for both roles.
//!
//! A session is driven by four calls in and three out:
//!
//! ```text
//! session.handle_text(&text, now)      session.poll_transmit()
//! session.handle_message(message, now) session.poll_event()
//! session.handle_timeout(now)          session.poll_timeout()
//! session.transport_closed()
//! ```
//!
//! No sockets, no clock, no tasks: `now` is a parameter, so timeouts and validity windows
//! are ordinary unit tests.
//!
//! # What the engine does
//!
//! * **Acknowledges everything, synchronously.** `S2J` requires a `ReceptionStatus` for
//!   every message except a `ReceptionStatus`, and the engine chooses it inside
//!   `handle_text` — `INVALID_DATA` or `INVALID_MESSAGE` from the codec,
//!   `INVALID_CONTENT` from the state table or the validator (with the failing rule's
//!   identifier in the `diagnostic_label`), otherwise `OK`. Nothing is held across an
//!   `await`, so the deadlock `[s2-json #22]` describes cannot happen.
//! * **Tracks what is outstanding.** Every message sent enters a ledger with a deadline;
//!   the matching acknowledgement resolves it, however late, and a deadline that passes
//!   produces an event rather than a stall. What the peer refuses is taken back.
//! * **Enforces the state table.** `S2C §State of communication` says what may be sent
//!   when; the engine refuses outbound messages at the call site and answers inbound ones
//!   with `INVALID_CONTENT`.
//! * **Resolves instructions.** An [`Instructed`] event carries the actuator, the
//!   operation mode, the factor, the power it implies and any timer in the way.
//! * **Remembers.** Descriptions, constraints, profiles, instruction statuses, timers
//!   and the active operation mode of every actuator, in a bounded [`Registry`].
//!
//! # Both roles, one engine
//!
//! [`RmSession`] and [`CemSession`] are the same [`Session`] with a different [`Role`]. One
//! of each can be wired back to back in memory; see `testing::Conversation`.

mod analyze;
mod cem;
mod engine;
mod event;
mod ledger;
mod registry;
mod rm;
mod state;
mod stats;

use alloc::string::String;

pub use analyze::{Analyzer, Observed};
pub use cem::{Cem, CemConfig, CemEvent, CemOptions, CemSession};
pub use engine::{Config, Role, Session};
pub use registry::Registry;
pub use rm::{Instructed, Rm, RmConfig, RmEvent, RmOptions, RmSession};
pub use state::{
    CloseReason, MessageHandle, Negotiation, OutOfOrderPolicy, Outgoing, SendError, SessionState,
};
pub use stats::{Backoff, Stats};

use crate::message::MessageKind;
use crate::types::Id;
use crate::types::common::ReceptionStatusValues;
use crate::validate::Report;

/// What an engine did with one inbound message.
#[derive(Debug, Clone, PartialEq)]
pub struct Inbound {
    /// What the message claimed to be, where that could be read at all.
    pub kind: Option<MessageKind>,
    /// The message's own `message_id`, where it had a readable one.
    ///
    /// `None` for a `ReceptionStatus`, which has no identifier of its own, and for a frame
    /// too broken to read one from. It is the key that joins an operator's log line, the
    /// `ReceptionStatus` this side sent, and the peer's own record of the exchange.
    pub message_id: Option<Id>,
    /// The reception status that was queued in reply.
    pub status: ReceptionStatusValues,
    /// Everything found, errors and warnings alike.
    pub report: Report,
}

impl Inbound {
    fn answered(kind: MessageKind, id: Id, status: ReceptionStatusValues, report: Report) -> Self {
        Self {
            kind: Some(kind),
            message_id: Some(id),
            status,
            report,
        }
    }

    /// Nothing was queued in reply.
    fn ignored(kind: Option<MessageKind>, message_id: Option<Id>) -> Self {
        Self {
            kind,
            message_id,
            status: ReceptionStatusValues::Ok,
            report: Report::new(),
        }
    }

    /// Whether the message was accepted.
    #[must_use]
    pub fn accepted(&self) -> bool {
        self.status == ReceptionStatusValues::Ok
    }
}

/// Why an application refuses a message the engine would have accepted.
///
/// Returned by the hook [`Session::set_inbound_policy`] installs. The text becomes the
/// `diagnostic_label`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// `INVALID_CONTENT`: the message is wrong in a way only this application can tell.
    /// The peer ignores it and goes on.
    Content(String),
    /// `TEMPORARY_ERROR`: this side cannot take it right now. The peer sends it again.
    Temporary(String),
    /// `PERMANENT_ERROR`: this side cannot recover. The peer disconnects.
    Permanent(String),
}

impl Refusal {
    fn into_parts(self) -> (ReceptionStatusValues, String) {
        match self {
            Self::Content(text) => (ReceptionStatusValues::InvalidContent, text),
            Self::Temporary(text) => (ReceptionStatusValues::TemporaryError, text),
            Self::Permanent(text) => (ReceptionStatusValues::PermanentError, text),
        }
    }
}
