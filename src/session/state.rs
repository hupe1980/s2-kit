//! Where a session is, how it ends, and what can stop a message from leaving.

use alloc::boxed::Box;
use alloc::string::String;

use crate::message::MessageKind;
use crate::types::common::ControlType;
use crate::types::{Id, WireProfile};

/// A message a driver should put on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    /// The encoded message, ready to send as one text frame.
    pub text: String,
    /// What it is.
    pub kind: MessageKind,
    /// Its identifier, for correlating with the acknowledgement that follows.
    pub message_id: Option<Id>,
}

/// A message that is waiting for its acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MessageHandle {
    /// The `message_id` that was sent.
    pub id: Id,
    /// What was sent.
    pub kind: MessageKind,
}

/// How the session agrees a protocol version with its peer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Negotiation {
    /// Exchange `Handshake` and `HandshakeResponse`, as a bare WebSocket session does.
    #[default]
    Handshake,
    /// The version was already agreed — by S2 Connect's session initiation, where
    /// `S2C §Communication - JSON messages` says the handshake messages "can not be
    /// sent".
    PreNegotiated(WireProfile),
}

/// Where a session has got to.
///
/// `Connected` and `ControlTypeSelected` are the standard's own two states,
/// `WebSocketConnected` and `ControlTypeActivated`. The rest are this crate's: a session
/// that has not started, one that is mid-handshake, and one that is over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    /// Nothing has been sent yet.
    Idle,
    /// The handshake is in progress.
    Handshaking,
    /// `WebSocketConnected`: details, measurements and forecasts flow.
    Connected,
    /// `ControlTypeActivated`. Note that `NOT_CONTROLABLE` is a legal selection and
    /// lands here too, with nothing control-type specific allowed after it.
    ControlTypeSelected(ControlType),
    /// Over, and why.
    Closed(CloseReason),
}

impl SessionState {
    /// Which row of `S2C §State of communication` this session is on.
    ///
    /// [`Idle`](Self::Idle) and [`Handshaking`](Self::Handshaking) are both
    /// [`Phase::Negotiating`](crate::validate::Phase::Negotiating): a session that has not
    /// opened and one that is mid-handshake have the same answer to "may this message
    /// cross?", which is *no, the two sides have not agreed which schema to read it
    /// against*.
    ///
    /// A [`Closed`](Self::Closed) session reports
    /// [`Phase::Connected`](crate::validate::Phase::Connected) and nothing reads
    /// it: every path that consults the table refuses on [`is_closed`](Self::is_closed)
    /// first.
    #[must_use]
    pub fn phase(&self) -> crate::validate::Phase {
        use crate::validate::Phase;
        match self {
            SessionState::Idle | SessionState::Handshaking => Phase::Negotiating,
            SessionState::Connected | SessionState::Closed(_) => Phase::Connected,
            SessionState::ControlTypeSelected(c) => Phase::selected(*c),
        }
    }

    /// The control type that is active, if it is one that can be instructed.
    #[must_use]
    pub fn active_control_type(&self) -> Option<ControlType> {
        match self {
            SessionState::ControlTypeSelected(c) if c.is_controllable() => Some(*c),
            _ => None,
        }
    }

    /// Whether instructions and statuses may flow.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active_control_type().is_some()
    }

    /// One word for a diagnostic.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            SessionState::Idle => "idle",
            SessionState::Handshaking => "handshaking",
            SessionState::Connected => "connected",
            SessionState::ControlTypeSelected(_) => "control type selected",
            SessionState::Closed(_) => "closed",
        }
    }

    /// Whether the session is over.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        matches!(self, SessionState::Closed(_))
    }
}

/// Why a session ended.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CloseReason {
    /// The application asked for it.
    #[error("closed locally")]
    Local,
    /// The peer sent a `SessionRequest`.
    #[error("the peer asked to {0:?}")]
    PeerRequested(crate::types::common::SessionRequestType),
    /// This side sent a `SessionRequest`.
    ///
    /// Distinct from [`PeerRequested`](Self::PeerRequested) because the two are not the
    /// same event to anybody reading a log: one is a device being told to go away, the
    /// other is a device deciding to. Both still carry the request type, because
    /// `RECONNECT` and `TERMINATE` differ in urgency whichever side asked
    /// (`S2J schemas/SessionRequestType`).
    #[error("this side asked to {0:?}")]
    LocallyRequested(crate::types::common::SessionRequestType),
    /// The peer, or the network, closed the transport.
    #[error("the transport closed")]
    TransportClosed,
    /// The transport failed, or a write to it did not finish in time.
    #[error("the transport failed: {0}")]
    TransportFailed(String),
    /// Nothing was heard from the peer for longer than the driver allows.
    #[error("the peer went silent")]
    Silent,
    /// The peer selected a version that was never offered.
    #[error("the peer selected protocol version {selected}, which was not offered")]
    UnsupportedVersion {
        /// What it chose.
        selected: crate::types::ProtocolVersion,
    },
    /// The two sides have no version in common.
    #[error("no protocol version is supported by both sides")]
    NoCommonVersion,
    /// The peer reported an error it cannot recover from.
    ///
    /// `S2J schemas/ReceptionStatusValues`: `PERMANENT_ERROR` — "Consequence: Disconnect."
    #[error("the peer reported a permanent error: {0}")]
    PermanentError(String),
    /// The peer did something the protocol does not allow, and the session was
    /// configured to close on it.
    #[error("protocol error: {0}")]
    ProtocolError(String),
}

/// What to do when a message arrives that is not allowed in the current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutOfOrderPolicy {
    /// Answer `INVALID_CONTENT`, report it, and carry on.
    ///
    /// `S2J schemas/ReceptionStatusValues` gives the consequence of `INVALID_CONTENT` as
    /// "Message is ignored, proceed if possible" — a peer that is early is not a peer
    /// that is hostile, and closing on it takes a resource out of a manager's reach for
    /// a race.
    #[default]
    Report,
    /// Answer, then close the session.
    Close,
}

/// Why an outbound message was refused before it reached the wire.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SendError {
    /// The session is over.
    #[error("the session is closed")]
    Closed,
    /// The message is not allowed in this state — the application learns at the call
    /// site rather than from the peer's rejection.
    #[error("{kind} is not allowed while the session is {state}")]
    NotAllowed {
        /// What was being sent.
        kind: MessageKind,
        /// Where the session is.
        state: &'static str,
    },
    /// The message does not exist in the negotiated wire profile.
    #[error("{kind} does not exist in S2 JSON {profile}")]
    NotInProfile {
        /// What was being sent.
        kind: MessageKind,
        /// The profile.
        profile: WireProfile,
    },
    /// The message is invalid, and sending it would only earn an `INVALID_CONTENT`.
    #[error("{0}")]
    Invalid(Box<crate::validate::Violation>),
    /// The `message_id` is already on its way or was already accepted. The peer would
    /// take the message for a repeated delivery and drop it.
    #[error("message id {0} was already used on this session")]
    DuplicateId(Id),
    /// The message holds a value JSON cannot carry.
    #[error(transparent)]
    Encode(#[from] crate::codec::EncodeError),
    /// A `ReceptionStatus`, which the session sends itself for every message it receives.
    #[error("the session sends its own acknowledgements")]
    Acknowledgement,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_state_reports_what_may_flow() {
        assert!(!SessionState::Connected.is_active());
        assert_eq!(SessionState::Connected.active_control_type(), None);
        let active = SessionState::ControlTypeSelected(ControlType::FillRateBasedControl);
        assert!(active.is_active());
        // NOT_CONTROLABLE is a selection, but nothing can be instructed after it.
        let inert = SessionState::ControlTypeSelected(ControlType::NotControllable);
        assert!(!inert.is_active());
        assert!(SessionState::Closed(CloseReason::Local).is_closed());
    }
}
