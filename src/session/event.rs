//! What a session tells its application.
//!
//! The two roles share most of their vocabulary, so it is written once, in
//! `session_event!`, and each role adds what only it can hear.

use alloc::string::String;

use super::state::{CloseReason, MessageHandle};
use crate::message::MessageKind;
use crate::types::common::{
    Consequence, ControlType, ReceptionStatusValues, RevokableObjects, SessionRequestType,
};
use crate::types::{Duration, Id, ProtocolVersion, WireProfile};
use crate::validate::Report;

/// Defines an event enum: the variants given, then the ones both roles have.
macro_rules! session_event {
    ($(#[$meta:meta])* $name:ident { $($own:tt)* }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq)]
        #[non_exhaustive]
        pub enum $name {
            $($own)*
            /// A protocol version was agreed.
            Negotiated {
                /// The version string that was chosen.
                version: ProtocolVersion,
                /// The wire shape it selects.
                profile: WireProfile,
            },
            /// A control type is active on both sides. A Resource Manager sends its
            /// system description now.
            Ready {
                /// What is active.
                control_type: ControlType,
            },
            /// The control type was deactivated.
            Deselected,
            /// A description that was published for the future is now in force.
            DescriptionActivated {
                /// Which message became effective.
                kind: MessageKind,
            },
            /// The peer withdrew an object it had published.
            Revoked {
                /// What kind.
                object_type: RevokableObjects,
                /// Which one.
                object_id: Id,
            },
            /// Something this side sent was accepted. It can follow
            /// [`AckTimedOut`](Self::AckTimedOut) when the answer was only late.
            Acked(MessageHandle),
            /// Something this side sent was refused, and has no effect.
            ///
            /// On [`Consequence::Retry`] the same message, with the same `message_id`,
            /// may be sent again.
            Nacked {
                /// What was refused.
                handle: MessageHandle,
                /// How.
                status: ReceptionStatusValues,
                /// What the peer said.
                diagnostic: Option<String>,
                /// What the standard says to do about it.
                consequence: Consequence,
            },
            /// Nothing came back in time for something this side sent. The session goes
            /// on; a late answer still counts, and the message may be sent again.
            AckTimedOut(MessageHandle),
            /// An acknowledgement arrived for something this side never sent.
            UnmatchedAck {
                /// What it was about.
                subject: Id,
                /// How it was answered.
                status: ReceptionStatusValues,
            },
            /// The peer asked to end or restart the session.
            SessionRequested {
                /// Reconnect or terminate.
                request: SessionRequestType,
                /// What it said about it.
                diagnostic: Option<String>,
            },
            /// An inbound message was refused, and why.
            Refused {
                /// What it claimed to be.
                kind: Option<MessageKind>,
                /// Its `message_id`, which the `ReceptionStatus` names. `None` when the
                /// text was too broken to find one.
                message_id: Option<Id>,
                /// The instruction's own `id`, when it was an instruction that decoded.
                /// This is what an `InstructionStatusUpdate` and a `RevokeObject` name.
                instruction_id: Option<Id>,
                /// How it was refused.
                status: ReceptionStatusValues,
                /// Everything wrong with it.
                report: Report,
            },
            /// An inbound message was accepted but is suspect.
            Warnings {
                /// What it was.
                kind: MessageKind,
                /// What is suspect about it.
                report: Report,
            },
            /// A message **this side** sent went out, and its own validator had something
            /// to say about it: a bug here that no peer has refused yet.
            OutboundWarnings {
                /// What was sent.
                kind: MessageKind,
                /// What this side's validator said.
                report: Report,
            },
            /// The session ended. Always the last event.
            Closed {
                /// Why.
                reason: CloseReason,
                /// The control type that was active, whose fail-safe now applies.
                control_type: Option<ControlType>,
                /// How long to wait before reconnecting, if reconnecting makes sense.
                ///
                /// Already jittered as `S2C §Reconnection strategy` prescribes when built
                /// with `std`; the un-jittered ceiling without it — draw with
                /// [`Backoff::delay`](super::Backoff::delay) there.
                reconnect_after: Option<Duration>,
            },
        }

        impl From<$crate::session::event::Shared> for $name {
            fn from(event: $crate::session::event::Shared) -> Self {
                use $crate::session::event::Shared as S;
                match event {
                    S::Negotiated { version, profile } => Self::Negotiated { version, profile },
                    S::Ready { control_type } => Self::Ready { control_type },
                    S::Deselected => Self::Deselected,
                    S::DescriptionActivated { kind } => Self::DescriptionActivated { kind },
                    S::Revoked { object_type, object_id } => {
                        Self::Revoked { object_type, object_id }
                    }
                    S::Acked(handle) => Self::Acked(handle),
                    S::Nacked { handle, status, diagnostic, consequence } => {
                        Self::Nacked { handle, status, diagnostic, consequence }
                    }
                    S::AckTimedOut(handle) => Self::AckTimedOut(handle),
                    S::UnmatchedAck { subject, status } => Self::UnmatchedAck { subject, status },
                    S::SessionRequested { request, diagnostic } => {
                        Self::SessionRequested { request, diagnostic }
                    }
                    S::Refused { kind, message_id, instruction_id, status, report } => {
                        Self::Refused { kind, message_id, instruction_id, status, report }
                    }
                    S::Warnings { kind, report } => Self::Warnings { kind, report },
                    S::OutboundWarnings { kind, report } => {
                        Self::OutboundWarnings { kind, report }
                    }
                    S::Closed { reason, control_type, reconnect_after } => {
                        Self::Closed { reason, control_type, reconnect_after }
                    }
                }
            }
        }
    };
}
pub(super) use session_event;

/// The events both roles have, before they are given a role.
#[derive(Debug)]
pub enum Shared {
    Negotiated {
        version: ProtocolVersion,
        profile: WireProfile,
    },
    Ready {
        control_type: ControlType,
    },
    Deselected,
    DescriptionActivated {
        kind: MessageKind,
    },
    Revoked {
        object_type: RevokableObjects,
        object_id: Id,
    },
    Acked(MessageHandle),
    Nacked {
        handle: MessageHandle,
        status: ReceptionStatusValues,
        diagnostic: Option<String>,
        consequence: Consequence,
    },
    AckTimedOut(MessageHandle),
    UnmatchedAck {
        subject: Id,
        status: ReceptionStatusValues,
    },
    SessionRequested {
        request: SessionRequestType,
        diagnostic: Option<String>,
    },
    Refused {
        kind: Option<MessageKind>,
        message_id: Option<Id>,
        instruction_id: Option<Id>,
        status: ReceptionStatusValues,
        report: Report,
    },
    Warnings {
        kind: MessageKind,
        report: Report,
    },
    OutboundWarnings {
        kind: MessageKind,
        report: Report,
    },
    Closed {
        reason: CloseReason,
        control_type: Option<ControlType>,
        reconnect_after: Option<Duration>,
    },
}
