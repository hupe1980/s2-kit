//! The engine behind both roles.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use super::event::Shared;
use super::ledger::Ledger;
use super::registry::{Effect, Registry, Scene};
use super::state::{
    CloseReason, MessageHandle, Negotiation, OutOfOrderPolicy, Outgoing, SendError, SessionState,
};
use super::stats::{Backoff, Stats};
use super::{Inbound, Refusal};
use crate::codec::{self, DecodeOptions, EncodeError, Strictness};
use crate::message::{Message, MessageKind};
use crate::types::common::{
    Consequence, ControlType, EnergyManagementRole, Handshake, ReceptionStatus,
    ReceptionStatusValues, RevokableObjects, RevokeObject, SessionRequest, SessionRequestType,
};
use crate::types::{Duration, Id, ProtocolVersion, Timestamp, WireProfile};
use crate::validate::{self, Context, Report, Severity, Validate, Violation, rules};

/// Which side of S2 a [`Session`] plays: [`Rm`](super::Rm) or [`Cem`](super::Cem).
///
/// Sealed. The methods are what the two sides do differently, and are not part of the
/// public interface.
pub trait Role: hooks::Hooks {
    /// The role, as the protocol names it.
    const ROLE: EnergyManagementRole;
    /// What this side tells its application about.
    type Event: From<Shared>;
    /// The settings only this side has.
    type Options: core::fmt::Debug + Clone + Default;
}

pub(super) mod hooks {
    #![allow(missing_docs, unused_variables)]
    use super::{
        EnergyManagementRole, Id, Message, MessageHandle, RevokableObjects, Role, Session,
        Timestamp, Violation,
    };

    /// Where the two roles differ. Unnameable outside the crate, which seals `Role`.
    pub trait Hooks: Sized {
        const PEER: EnergyManagementRole;
        type State;

        /// The version is agreed.
        fn connected(s: &mut Session<Self>, now: Timestamp)
        where
            Self: Role,
        {
        }
        /// A handshake message arrived while the version is still open.
        fn handshake(s: &mut Session<Self>, message: &Message, now: Timestamp)
        where
            Self: Role;
        /// A message is about to be answered `OK`.
        fn accepting(s: &mut Session<Self>, message: &Message, now: Timestamp)
        where
            Self: Role,
        {
        }
        /// A message was answered `OK` and recorded.
        fn accepted(s: &mut Session<Self>, message: Message, now: Timestamp)
        where
            Self: Role;
        /// The peer withdrew one of its objects.
        fn revoked(s: &mut Session<Self>, object: (RevokableObjects, Id), now: Timestamp)
        where
            Self: Role,
        {
        }
        /// A message went out.
        fn sent(s: &mut Session<Self>, message: &Message)
        where
            Self: Role,
        {
        }
        /// The peer answered something this side sent.
        fn answered(s: &mut Session<Self>, handle: MessageHandle, accepted: bool)
        where
            Self: Role,
        {
        }
        /// When this side next has something of its own to do.
        fn next_due(s: &Session<Self>) -> Option<Timestamp>
        where
            Self: Role,
        {
            None
        }
        /// Do it.
        fn run_next(s: &mut Session<Self>, now: Timestamp)
        where
            Self: Role,
        {
        }
        /// The control type changed, or the session ended.
        fn control_type_ended(s: &mut Session<Self>)
        where
            Self: Role,
        {
        }
        /// Whether a warning about an outbound message is to stop it.
        fn enforces(options: &Self::Options, violation: &Violation) -> bool
        where
            Self: Role,
        {
            false
        }
    }
}

/// How a [`Session`] behaves. The same for both roles, but for [`options`](Self::options).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config<R: Role> {
    /// How the protocol version is agreed.
    pub negotiation: Negotiation,
    /// The versions this side speaks, most preferred first.
    ///
    /// The default is both, because deployed implementations still negotiate
    /// `0.0.2-beta` while the schemas are tagged `v1.0.0`.
    pub versions: Vec<ProtocolVersion>,
    /// How long to wait for an acknowledgement before reporting a timeout.
    ///
    /// A timeout is an **event**, not a disconnect, so this value is low-stakes.
    pub ack_timeout: Duration,
    /// What to do about a message that is not allowed in the current state.
    ///
    /// See [`strict_ordering`](Self::strict_ordering).
    pub out_of_order: OutOfOrderPolicy,
    /// How far a peer's clock may differ before it is worth reporting.
    pub skew_tolerance: Duration,
    /// The largest inbound message that will be parsed.
    pub max_message_bytes: usize,
    /// Whether to prune unknown properties rather than refuse the message.
    pub strictness: Strictness,
    /// Whether to validate outbound messages and refuse to send an invalid one.
    pub validate_outbound: bool,
    /// How many reconnection attempts have already failed.
    ///
    /// See [`after_failed_attempts`](Self::after_failed_attempts).
    pub reconnect_attempt: u32,
    /// What only this role can be told.
    pub options: R::Options,
}

impl<R: Role> Default for Config<R> {
    fn default() -> Self {
        Self {
            negotiation: Negotiation::Handshake,
            versions: alloc::vec![ProtocolVersion::V1_0_0, ProtocolVersion::V0_0_2_BETA],
            ack_timeout: Duration::from_secs(5),
            out_of_order: OutOfOrderPolicy::Report,
            skew_tolerance: Duration::from_secs(30),
            max_message_bytes: DecodeOptions::DEFAULT_MAX_BYTES,
            strictness: Strictness::Strict,
            validate_outbound: true,
            reconnect_attempt: 0,
            options: R::Options::default(),
        }
    }
}

impl<R: Role> Config<R> {
    /// Use a version that was already agreed, as S2 Connect does.
    #[must_use]
    pub fn pre_negotiated(mut self, profile: WireProfile) -> Self {
        self.negotiation = Negotiation::PreNegotiated(profile);
        self
    }

    /// Speak exactly these versions, most preferred first.
    #[must_use]
    pub fn versions(mut self, versions: impl IntoIterator<Item = ProtocolVersion>) -> Self {
        self.versions = versions.into_iter().collect();
        self
    }

    /// Wait this long for an acknowledgement.
    #[must_use]
    pub fn ack_timeout(mut self, timeout: Duration) -> Self {
        self.ack_timeout = timeout;
        self
    }

    /// Close the session when a message arrives out of order, instead of reporting it.
    ///
    /// Choose this for a Resource Manager that drives equipment over a bare WebSocket. A
    /// `SelectControlType` or instruction before the `HandshakeResponse` was decoded
    /// under a schema version nobody agreed, and so would everything after it. Under S2
    /// Connect the version is agreed before the first message, so this cannot happen.
    /// The default, [`OutOfOrderPolicy::Report`], suits a gateway or analyzer.
    #[must_use]
    pub fn strict_ordering(mut self) -> Self {
        self.out_of_order = OutOfOrderPolicy::Close;
        self
    }

    /// Remove properties the schema does not define, and warn, instead of refusing the
    /// message.
    #[must_use]
    pub fn lenient(mut self) -> Self {
        self.strictness = Strictness::Lenient;
        self
    }

    /// Stop checking outbound messages before they go.
    ///
    /// On by default, because learning at the call site beats earning an
    /// `INVALID_CONTENT` from a peer. Turn it off for a bridge that must forward exactly
    /// what it was handed, or for a test that needs a peer's refusal rather than its own.
    #[must_use]
    pub fn without_outbound_validation(mut self) -> Self {
        self.validate_outbound = false;
        self
    }

    /// Start this session knowing that `attempts` reconnections have already failed.
    ///
    /// What makes the `reconnect_after` on a `Closed` event grow. A session is one
    /// connection, so the application owns the reconnection loop and with it the counter:
    /// reset it to zero after a session that reached `Connected`, and increment it after
    /// one that did not.
    #[must_use]
    pub const fn after_failed_attempts(mut self, attempts: u32) -> Self {
        self.reconnect_attempt = attempts;
        self
    }
}

/// One side of one S2 session: an [`RmSession`](super::RmSession) or a
/// [`CemSession`](super::CemSession).
///
/// Sans-I/O: it never touches a socket and never reads a clock. Feed it text and a
/// `now`, drain what it wants to send, drain what it wants to tell you.
///
/// Every call that takes a `now` first does what was already due, in time order: a
/// description whose `valid_from` has passed is in force before the next message is
/// judged, however late [`handle_timeout`](Self::handle_timeout) is called.
pub struct Session<R: Role> {
    pub(super) config: Config<R>,
    state: SessionState,
    profile: WireProfile,
    negotiated: Option<ProtocolVersion>,
    outbox: VecDeque<Outgoing>,
    events: VecDeque<R::Event>,
    ledger: Ledger,
    registry: Registry,
    stats: Stats,
    policy: Option<Policy>,
    /// How many identifiers this side has minted.
    minted: u64,
    pub(super) role: R::State,
}

type Policy = Box<dyn FnMut(&Message) -> Option<Refusal> + Send>;

impl<R: Role> core::fmt::Debug for Session<R> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Session")
            .field("role", &R::ROLE)
            .field("state", &self.state)
            .field("profile", &self.profile)
            .field("outstanding_acks", &self.ledger.waiting())
            .field("queued", &self.outbox.len())
            .finish_non_exhaustive()
    }
}

impl<R: Role> Session<R> {
    pub(super) fn with_role(config: Config<R>, role: R::State) -> Self {
        Self {
            profile: match config.negotiation {
                Negotiation::PreNegotiated(profile) => profile,
                Negotiation::Handshake => WireProfile::V1_0_0,
            },
            config,
            state: SessionState::Idle,
            negotiated: None,
            outbox: VecDeque::new(),
            events: VecDeque::new(),
            ledger: Ledger::default(),
            registry: Registry::default(),
            stats: Stats::default(),
            policy: None,
            minted: 0,
            role,
        }
    }

    /// Install a hook consulted before an inbound message is accepted.
    ///
    /// The engine chooses every other answer itself, synchronously, so that an
    /// acknowledgement can never be forgotten or delayed. This is for what only the
    /// application knows: [`Refusal`] says what it can answer. The hook runs inside
    /// [`handle_text`](Self::handle_text) and must not block.
    ///
    /// ```
    /// use s2_kit::prelude::*;
    /// use s2_kit::session::Refusal;
    ///
    /// let mut cem = CemSession::new(CemConfig::default());
    /// let storage_available = false;
    /// cem.set_inbound_policy(move |message| {
    ///     (!storage_available && message.kind() == MessageKind::PowerForecast)
    ///         .then(|| Refusal::Temporary("the forecast store is offline".into()))
    /// });
    /// ```
    pub fn set_inbound_policy(
        &mut self,
        policy: impl FnMut(&Message) -> Option<Refusal> + Send + 'static,
    ) {
        self.policy = Some(Box::new(policy));
    }

    /// Where the session has got to.
    #[must_use]
    pub const fn state(&self) -> &SessionState {
        &self.state
    }

    /// The wire profile in use.
    #[must_use]
    pub const fn profile(&self) -> WireProfile {
        self.profile
    }

    /// The version string the handshake settled on, exactly as it crossed the wire, or
    /// the one agreed in advance. `None` until then.
    #[must_use]
    pub const fn negotiated_version(&self) -> Option<&ProtocolVersion> {
        self.negotiated.as_ref()
    }

    /// Everything both sides have published.
    #[must_use]
    pub const fn registry(&self) -> &Registry {
        &self.registry
    }

    /// What this session has done, for an operator's metrics rather than for the
    /// application.
    #[must_use]
    pub const fn stats(&self) -> Stats {
        self.stats
    }

    /// Begin. Has no effect on a session that is already open.
    ///
    /// Each side sends its `Handshake`; neither order is wrong. With a version already
    /// agreed there is none, and a Resource Manager describes itself at once, as
    /// `S2C §Communication - JSON messages` requires.
    pub fn open(&mut self, now: Timestamp) {
        if self.state != SessionState::Idle {
            return;
        }
        match self.config.negotiation {
            Negotiation::Handshake => {
                self.state = SessionState::Handshaking;
                let message_id = self.next_message_id();
                self.transmit_own(
                    Handshake {
                        message_id,
                        role: R::ROLE,
                        supported_protocol_versions: Some(self.config.versions.clone()),
                    },
                    now,
                );
            }
            Negotiation::PreNegotiated(profile) => self.connect(profile.version(), profile, now),
        }
    }

    /// The version is agreed; messages can flow.
    pub(super) fn connect(
        &mut self,
        version: ProtocolVersion,
        profile: WireProfile,
        now: Timestamp,
    ) {
        self.profile = profile;
        self.negotiated = Some(version.clone());
        self.state = SessionState::Connected;
        self.say(Shared::Negotiated { version, profile });
        R::connected(self, now);
    }

    /// The next message to put on the wire.
    pub fn poll_transmit(&mut self) -> Option<Outgoing> {
        self.outbox.pop_front()
    }

    /// The next thing the application needs to know.
    pub fn poll_event(&mut self) -> Option<R::Event> {
        self.events.pop_front()
    }

    /// When [`handle_timeout`](Self::handle_timeout) next has something to do. `None`
    /// once the session is over: nothing it still holds can resolve.
    #[must_use]
    pub fn poll_timeout(&self) -> Option<Timestamp> {
        if self.state.is_closed() {
            return None;
        }
        [
            self.ledger.next_deadline(),
            self.registry.next_activation(),
            R::next_due(self),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Let time pass: put descriptions into force, start scheduled instructions, and
    /// report what went unanswered.
    pub fn handle_timeout(&mut self, now: Timestamp) {
        if self.state.is_closed() {
            return;
        }
        self.run_due(now);
        for handle in self.ledger.expire(now) {
            self.stats.ack_timeouts += 1;
            self.say(Shared::AckTimedOut(handle));
        }
    }

    /// Do everything that is due, in the order it fell due.
    ///
    /// A description comes before an instruction due at the same instant, which is then
    /// explained against that description.
    fn run_due(&mut self, now: Timestamp) {
        while !self.state.is_closed() {
            let activation = self.registry.next_activation().filter(|at| *at <= now);
            let work = R::next_due(self).filter(|at| *at <= now);
            match (activation, work) {
                (Some(a), w) if w.is_none_or(|w| a <= w) => {
                    if let Some(kind) = self.registry.activate_next(now) {
                        self.say(Shared::DescriptionActivated { kind });
                    }
                }
                (_, Some(_)) => R::run_next(self, now),
                _ => return,
            }
        }
    }

    /// Feed in one text frame. Never fails: every failure is answered and reported.
    ///
    /// A frame that arrives after the session is over is ignored rather than answered,
    /// because nobody is left to read the answer.
    pub fn handle_text(&mut self, text: &str, now: Timestamp) -> Inbound {
        if self.state.is_closed() {
            let peek = codec::peek(text).ok();
            return Inbound::ignored(
                peek.as_ref().and_then(|p| p.kind),
                peek.and_then(|p| p.message_id),
            );
        }
        self.open(now);
        let options = DecodeOptions {
            strictness: self.config.strictness,
            profile: self.profile,
            max_bytes: self.config.max_message_bytes,
        };
        match codec::decode_with(text, &options) {
            Ok(decoded) => {
                let report = decoded.warnings();
                self.receive(decoded.message, report, now)
            }
            Err(error) => {
                self.stats.received += 1;
                self.stats.undecodable += 1;
                let peek = error.peek();
                let kind = peek.and_then(|p| p.kind);
                let message_id = peek.and_then(|p| p.message_id);
                let mut report = Report::new();
                report.push(rules::DECODE_FAILED, "", error.to_string());
                let answer = error.reception_status();
                let status = answer.status;
                // A `ReceptionStatus` is never acknowledged, even a broken one:
                // answering it would be an infinite politeness.
                if kind != Some(MessageKind::ReceptionStatus) {
                    self.acknowledge(answer);
                }
                self.refused(kind, message_id, None, status, report)
            }
        }
    }

    /// Feed in one already-decoded message.
    pub fn handle_message(&mut self, message: Message, now: Timestamp) -> Inbound {
        if self.state.is_closed() {
            return Inbound::ignored(Some(message.kind()), message.id());
        }
        self.open(now);
        self.receive(message, Report::new(), now)
    }

    fn receive(&mut self, message: Message, mut report: Report, now: Timestamp) -> Inbound {
        self.stats.received += 1;
        self.run_due(now);
        let kind = message.kind();
        let id = match (&message, message.id()) {
            (Message::ReceptionStatus(status), _) => {
                self.settle(status, now);
                return Inbound::ignored(Some(kind), None);
            }
            (_, None) => return Inbound::ignored(Some(kind), None),
            (_, Some(id)) => id,
        };

        // A repeated delivery is answered again and not processed twice, which makes the
        // engine idempotent under a peer or a proxy that retries.
        if self.ledger.has_accepted(id) {
            self.acknowledge(ReceptionStatus::ok(id));
            self.stats.duplicates += 1;
            report.push_related(
                rules::DUPLICATE_MESSAGE_ID,
                "/message_id",
                alloc::format!("{id} was already accepted; not processed again"),
                [id],
            );
            let warning = report.clone();
            self.say(Shared::Warnings {
                kind,
                report: warning,
            });
            return Inbound::answered(kind, id, ReceptionStatusValues::Ok, report);
        }

        report.extend(message.validate(&self.context(R::PEER, now)));
        if report.has_errors() {
            let status = ReceptionStatusValues::InvalidContent;
            let diagnostic = report.diagnostic_label();
            self.acknowledge(ReceptionStatus {
                subject_message_id: id,
                status,
                diagnostic_label: diagnostic.clone(),
            });
            let out_of_order = report.contains(rules::NOT_ALLOWED_IN_STATE)
                || report.contains(rules::NOT_ALLOWED_FOR_ROLE);
            let instruction = message.instruction_id();
            let inbound = self.refused(Some(kind), Some(id), instruction, status, report);
            if out_of_order && self.config.out_of_order == OutOfOrderPolicy::Close {
                self.close_with(CloseReason::ProtocolError(diagnostic.unwrap_or_default()));
            }
            return inbound;
        }

        // The application's only chance to refuse something it cannot store or act on.
        if let Some(refusal) = self.policy.as_mut().and_then(|policy| policy(&message)) {
            let (status, diagnostic) = refusal.into_parts();
            report.push(rules::APPLICATION_REFUSED, "", diagnostic.clone());
            self.acknowledge(ReceptionStatus::error(id, status, diagnostic));
            let instruction = message.instruction_id();
            return self.refused(Some(kind), Some(id), instruction, status, report);
        }

        R::accepting(self, &message, now);
        self.acknowledge(ReceptionStatus::ok(id));
        self.ledger.accepted(id);
        if !report.is_empty() {
            self.stats.accepted_with_warnings += 1;
            let report = report.clone();
            self.say(Shared::Warnings { kind, report });
        }
        self.accept(message, now);
        Inbound::answered(kind, id, ReceptionStatusValues::Ok, report)
    }

    /// Report a message that was refused.
    fn refused(
        &mut self,
        kind: Option<MessageKind>,
        message_id: Option<Id>,
        instruction_id: Option<Id>,
        status: ReceptionStatusValues,
        report: Report,
    ) -> Inbound {
        self.say(Shared::Refused {
            kind,
            message_id,
            instruction_id,
            status,
            report: report.clone(),
        });
        Inbound {
            kind,
            message_id,
            status,
            report,
        }
    }

    /// Act on a message that has been answered `OK`.
    fn accept(&mut self, message: Message, now: Timestamp) {
        match &message {
            Message::Handshake(_) | Message::HandshakeResponse(_) => {
                // The version is agreed once. Under S2 Connect that was before the first
                // message, and a peer that handshakes anyway changes nothing.
                if self.state == SessionState::Handshaking {
                    R::handshake(self, &message, now);
                }
                return;
            }
            Message::SelectControlType(select) => {
                self.select(select.control_type);
                return;
            }
            Message::SessionRequest(request) => {
                self.say(Shared::SessionRequested {
                    request: request.request,
                    diagnostic: request.diagnostic_label.clone(),
                });
                self.close_with(CloseReason::PeerRequested(request.request));
                return;
            }
            Message::RevokeObject(revoke) => {
                let (object_type, object_id) = (revoke.object_type, revoke.object_id);
                self.registry.revoke(R::PEER, object_type, object_id);
                R::revoked(self, (object_type, object_id), now);
                self.say(Shared::Revoked {
                    object_type,
                    object_id,
                });
                return;
            }
            _ => {}
        }
        self.registry.record(&message, now);
        R::accepted(self, message, now);
    }

    /// Put a control type into force.
    pub(super) fn select(&mut self, control_type: ControlType) {
        let next = if control_type == ControlType::NoSelection {
            SessionState::Connected
        } else {
            SessionState::ControlTypeSelected(control_type)
        };
        if self.state != next {
            self.state = next;
            self.registry.control_type_changed();
            R::control_type_ended(self);
        }
        self.say(match control_type {
            ControlType::NoSelection => Shared::Deselected,
            control_type => Shared::Ready { control_type },
        });
    }

    /// Match an acknowledgement to what it answers.
    fn settle(&mut self, status: &ReceptionStatus, now: Timestamp) {
        let accepted = status.status == ReceptionStatusValues::Ok;
        let Some(entry) = self.ledger.settle(status.subject_message_id, accepted) else {
            self.stats.unmatched_acks += 1;
            self.say(Shared::UnmatchedAck {
                subject: status.subject_message_id,
                status: status.status,
            });
            return;
        };
        self.stats.record_latency(entry.latency(now));
        let handle = entry.handle;
        R::answered(self, handle, accepted);
        if accepted {
            self.stats.acked += 1;
            if let Effect::Revocation(kind, id) = entry.effect {
                self.registry.revoke(R::ROLE, kind, id);
            }
            self.say(Shared::Acked(handle));
            return;
        }
        self.stats.nacked += 1;
        if let Some(effect) = self.ledger.inherit(handle.id, entry.effect) {
            self.registry.undo(handle.id, effect, now);
        }
        let consequence = status.status.consequence();
        self.say(Shared::Nacked {
            handle,
            status: status.status,
            diagnostic: status.diagnostic_label.clone(),
            consequence,
        });
        if consequence == Consequence::Disconnect {
            let diagnostic = status.diagnostic_label.clone();
            self.close_with(CloseReason::PermanentError(
                diagnostic.unwrap_or_else(|| "no diagnostic".to_string()),
            ));
        }
    }

    /// Send a message.
    ///
    /// Refused at the call site when the session is not in a state that allows it, when
    /// it does not exist in the negotiated profile, or — unless `validate_outbound` is
    /// off — when it would only earn an `INVALID_CONTENT` in reply.
    ///
    /// A message the peer refused, or never answered, may be sent again as it is. Any
    /// other `message_id` can be used once.
    pub fn send(
        &mut self,
        message: impl Into<Message>,
        now: Timestamp,
    ) -> Result<MessageHandle, SendError> {
        self.run_due(now);
        self.dispatch(&message.into(), now)
    }

    /// [`send`](Self::send), from inside the engine.
    pub(super) fn dispatch(
        &mut self,
        message: &Message,
        now: Timestamp,
    ) -> Result<MessageHandle, SendError> {
        let kind = message.kind();
        if self.state.is_closed() {
            return Err(SendError::Closed);
        }
        let Some(id) = message.id() else {
            return Err(SendError::Acknowledgement);
        };
        if !kind.exists_in(self.profile) {
            return Err(SendError::NotInProfile {
                kind,
                profile: self.profile,
            });
        }
        if !validate::allowed(self.state.phase(), R::ROLE, kind).is_allowed() {
            return Err(SendError::NotAllowed {
                kind,
                state: self.state.name(),
            });
        }
        if self.ledger.is_spent(id) {
            return Err(SendError::DuplicateId(id));
        }
        if self.config.validate_outbound {
            let report = message.validate(&self.context(R::ROLE, now));
            // Sending an unanswered instruction again uses its identifier again.
            let retry = self.ledger.is_late(id);
            let stops = report.violations().iter().find(|v| {
                (v.severity == Severity::Error || R::enforces(&self.config.options, v))
                    && !(retry && v.rule == rules::DUPLICATE_INSTRUCTION_ID)
            });
            if let Some(violation) = stops {
                return Err(SendError::Invalid(Box::new(violation.clone())));
            }
            if !report.is_empty() && !retry {
                self.stats.sent_with_warnings += 1;
                self.say(Shared::OutboundWarnings { kind, report });
            }
        }
        let ends = match message {
            Message::SessionRequest(request) => Some(request.request),
            _ => None,
        };
        let handle = self.transmit(id, message, now)?;
        // Having asked to end the session, this side stops using it. The request is
        // already queued, so the peer still hears about it.
        if let Some(request) = ends {
            self.close_with(CloseReason::LocallyRequested(request));
        }
        Ok(handle)
    }

    /// Queue a message, record what it publishes, and expect an answer.
    fn transmit(
        &mut self,
        id: Id,
        message: &Message,
        now: Timestamp,
    ) -> Result<MessageHandle, EncodeError> {
        let kind = message.kind();
        let handle = MessageHandle { id, kind };
        self.enqueue(message)?;
        let effect = self.registry.record(message, now);
        let deadline = now.checked_add(self.config.ack_timeout).unwrap_or(now);
        self.ledger.sent(handle, effect, now, deadline);
        R::sent(self, message);
        Ok(handle)
    }

    /// Send a message of the engine's own, which is outside what the state table and the
    /// validator are asked about.
    pub(super) fn transmit_own(&mut self, message: impl Into<Message>, now: Timestamp) {
        let message = message.into();
        if let Some(id) = message.id() {
            let sent = self.transmit(id, &message, now);
            debug_assert!(sent.is_ok(), "{sent:?}");
        }
    }

    /// Answer an inbound message, as the standard requires of every message but one.
    fn acknowledge(&mut self, status: ReceptionStatus) {
        if status.status != ReceptionStatusValues::Ok {
            self.stats.refused += 1;
        }
        let queued = self.enqueue(&Message::from(status));
        debug_assert!(queued.is_ok(), "{queued:?}");
    }

    fn enqueue(&mut self, message: &Message) -> Result<(), EncodeError> {
        let text = codec::encode(message)?;
        self.stats.sent += 1;
        self.outbox.push_back(Outgoing {
            text,
            kind: message.kind(),
            message_id: message.id(),
        });
        Ok(())
    }

    /// Withdraw something this side published earlier. It is gone once the peer accepts.
    pub fn revoke(
        &mut self,
        object_type: RevokableObjects,
        object_id: Id,
        now: Timestamp,
    ) -> Result<MessageHandle, SendError> {
        let message_id = self.next_message_id();
        self.send(
            RevokeObject {
                message_id,
                object_type,
                object_id,
            },
            now,
        )
    }

    /// Ask the peer to end or restart the session, and end it here.
    pub fn request_session(
        &mut self,
        request: SessionRequestType,
        diagnostic: Option<String>,
        now: Timestamp,
    ) -> Result<MessageHandle, SendError> {
        let message_id = self.next_message_id();
        self.send(
            SessionRequest {
                message_id,
                request,
                diagnostic_label: diagnostic,
            },
            now,
        )
    }

    /// End the session locally, without telling the peer.
    pub fn close(&mut self) {
        self.close_with(CloseReason::Local);
    }

    /// Tell the session that its transport is gone.
    pub fn transport_closed(&mut self) {
        self.close_with(CloseReason::TransportClosed);
    }

    /// End the session for the given reason. Has no effect on one that is over.
    pub fn close_with(&mut self, reason: CloseReason) {
        if self.state.is_closed() {
            return;
        }
        let reconnect_after = match &reason {
            // Nothing to come back to.
            CloseReason::Local => None,
            // `RECONNECT` — "Please reconnect the WebSocket session" — is an
            // instruction to come straight back, whoever sent it.
            CloseReason::PeerRequested(SessionRequestType::Reconnect)
            | CloseReason::LocallyRequested(SessionRequestType::Reconnect) => Some(Duration::ZERO),
            // `S2C §Reconnection strategy`: `random(0, min(max, base × 2^n))`. Drawn here
            // when there is an RNG to draw from, so that a fleet does not reconnect in
            // lockstep; without `std` it is the ceiling, and the firmware draws.
            #[cfg(feature = "std")]
            _ => Some(Backoff::default().delay_with(self.config.reconnect_attempt)),
            #[cfg(not(feature = "std"))]
            _ => Some(Backoff::default().ceiling(self.config.reconnect_attempt)),
        };
        let control_type = self.state.active_control_type();
        self.state = SessionState::Closed(reason.clone());
        R::control_type_ended(self);
        self.say(Shared::Closed {
            reason,
            control_type,
            reconnect_after,
        });
    }

    pub(super) fn say(&mut self, event: impl Into<R::Event>) {
        self.events.push_back(event.into());
    }

    /// What a message from `sender` is judged against.
    pub(super) fn context(&self, sender: EnergyManagementRole, now: Timestamp) -> Context<'_> {
        self.registry.context(&Scene {
            profile: self.profile,
            sender,
            phase: self.state.phase(),
            s2_connect: matches!(self.config.negotiation, Negotiation::PreNegotiated(_)),
            now,
            skew_tolerance: self.config.skew_tolerance,
        })
    }

    /// An identifier for a message the engine is generating itself.
    ///
    /// A UUIDv4 with `uuid`, because `s2energy` refuses an `ID` that is not one;
    /// otherwise a per-session counter prefixed with the role, `rm-1`, which the pattern
    /// allows. Either way it must be **unique**: a repeated `message_id` reads as a
    /// repeated delivery to the peer.
    pub(super) fn next_message_id(&mut self) -> Id {
        self.minted += 1;
        #[cfg(feature = "uuid")]
        {
            Id::generate()
        }
        #[cfg(not(feature = "uuid"))]
        {
            let prefix = match R::ROLE {
                EnergyManagementRole::Rm => "rm",
                EnergyManagementRole::Cem => "cem",
            };
            Id::parse(&alloc::format!("{prefix}-{}", self.minted)).unwrap_or(Id::NIL)
        }
    }
}
