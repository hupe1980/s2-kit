//! What only a Customer Energy Manager does.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use super::engine::{Config, Role, Session, hooks::Hooks};
use super::event::session_event;
use super::state::{CloseReason, MessageHandle, SendError};
use crate::message::{Message, MessageKind};
use crate::types::common::{
    Consequence, ControlType, EnergyManagementRole, HandshakeResponse, InstructionStatusUpdate,
    PowerForecast, PowerMeasurement, ReceptionStatusValues, ResourceManagerDetails,
    RevokableObjects, SelectControlType, SessionRequestType,
};
use crate::types::{Duration, Id, ProtocolVersion, Timestamp, WireProfile};
use crate::validate::{Report, Violation, rules};

/// The Customer Energy Manager's side: chooses a control type and sends instructions.
#[derive(Debug, Clone, Copy)]
pub struct Cem;

/// A Customer Energy Manager's side of one S2 session.
///
/// [`crate::testing::Conversation`] wires one to an [`RmSession`](super::RmSession) in
/// memory.
pub type CemSession = Session<Cem>;

/// How a [`CemSession`] behaves.
pub type CemConfig = Config<Cem>;

/// The settings only a Customer Energy Manager has.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct CemOptions {
    /// Whether to refuse to send an instruction whose transition a timer blocks.
    ///
    /// Set with [`CemConfig::enforce_transitions`].
    pub enforce_transitions: bool,
}

impl CemConfig {
    /// Refuse to send an instruction whose transition a timer blocks, instead of sending
    /// it with a warning.
    ///
    /// Off by default: a Resource Manager may change mode without being asked and even
    /// without a described transition (S2 documentation, *Operation modes*), so the
    /// manager's picture of the timers is always slightly stale. Refusing to send on a
    /// stale picture is worse than sending and being told no.
    #[must_use]
    pub fn enforce_transitions(mut self) -> Self {
        self.options.enforce_transitions = true;
        self
    }
}

session_event! {
    /// Something a Customer Energy Manager's application needs to know about.
    CemEvent {
        /// The resource described itself. Now a control type can be selected.
        ResourceDescribed(Box<ResourceManagerDetails>),
        /// The resource published a description or a constraint.
        Description {
            /// Which message.
            kind: MessageKind,
            /// The message.
            message: Message,
        },
        /// The resource reported a status.
        Status {
            /// Which message.
            kind: MessageKind,
            /// The message.
            message: Message,
        },
        /// A measurement arrived.
        Measurement(Box<PowerMeasurement>),
        /// A forecast arrived.
        Forecast(Box<PowerForecast>),
        /// What became of an instruction this manager sent.
        ///
        /// The whole update, not just the status: `timestamp` is "when status_type has
        /// changed the last time", which is **not** when the message arrived, and a
        /// manager reconciling a late `SUCCEEDED` against its own dispatch log needs the
        /// difference.
        InstructionStatus(InstructionStatusUpdate),
        /// The resource reported on a timer.
        ///
        /// Reported, not *finished*: `S2J messages/*.TimerStatus.finished_at` says that
        /// "if the timer was never started, the value can be an arbitrary DateTimeStamp
        /// in the past". What can be relied on is that a `finished_at` in the future
        /// blocks and everything else does not.
        TimerReported {
            /// The actuator it belongs to, where the control type has actuators.
            actuator: Option<Id>,
            /// Which timer.
            timer: Id,
            /// When it finishes.
            finished_at: Timestamp,
        },
    }
}

/// Selections the resource has not answered yet, in the order they were sent.
type Selections = Vec<(Id, ControlType)>;

impl CemSession {
    /// A manager's side of a session, not yet opened.
    #[must_use]
    pub fn new(config: CemConfig) -> Self {
        Self::with_role(config, Selections::new())
    }

    /// The resource's details, once it has sent them.
    #[must_use]
    pub fn details(&self) -> Option<&ResourceManagerDetails> {
        self.registry().details.as_ref()
    }

    /// Activate a control type.
    ///
    /// The session does not become active until the resource acknowledges it, which is
    /// when [`CemEvent::Ready`] arrives.
    pub fn select_control_type(
        &mut self,
        control_type: ControlType,
        now: Timestamp,
    ) -> Result<MessageHandle, SendError> {
        let message_id = self.next_message_id();
        self.send(
            SelectControlType {
                message_id,
                control_type,
            },
            now,
        )
    }

    /// Send an instruction: [`send`](Self::send), under the name a manager looks for.
    pub fn instruct(
        &mut self,
        instruction: impl Into<Message>,
        now: Timestamp,
    ) -> Result<MessageHandle, SendError> {
        self.send(instruction, now)
    }
}

impl Role for Cem {
    const ROLE: EnergyManagementRole = EnergyManagementRole::Cem;
    type Event = CemEvent;
    type Options = CemOptions;
}

impl Hooks for Cem {
    const PEER: EnergyManagementRole = EnergyManagementRole::Rm;
    type State = Selections;

    fn handshake(s: &mut CemSession, message: &Message, now: Timestamp) {
        let Message::Handshake(handshake) = message else {
            return;
        };
        // The manager chooses: `S2J messages/Handshake` makes the version list mandatory
        // for the RM and optional for the CEM. Canonical comparison, not `==`: an RM that
        // speaks S2 Connect as well offers `v1.0.0` where this list holds `1.0.0`. What
        // goes back out is this side's own spelling.
        let theirs = handshake.supported_protocol_versions.as_deref();
        let chosen = s
            .config
            .versions
            .iter()
            .filter(|ours| theirs.is_some_and(|list| list.iter().any(|v| ours.matches(v))))
            .find_map(|ours| Some((ours.clone(), ours.wire_profile()?)));
        let Some((version, profile)) = chosen else {
            s.close_with(CloseReason::NoCommonVersion);
            return;
        };
        let message_id = s.next_message_id();
        let selected_protocol_version = version.clone();
        s.transmit_own(
            HandshakeResponse {
                message_id,
                selected_protocol_version,
            },
            now,
        );
        s.connect(version, profile, now);
    }

    fn accepted(s: &mut CemSession, message: Message, _now: Timestamp) {
        let timer = |actuator, timer, finished_at| CemEvent::TimerReported {
            actuator,
            timer,
            finished_at,
        };
        let kind = message.kind();
        s.say(match message {
            Message::ResourceManagerDetails(details) => CemEvent::ResourceDescribed(details),
            Message::PowerMeasurement(m) => CemEvent::Measurement(Box::new(m)),
            Message::PowerForecast(f) => CemEvent::Forecast(f),
            Message::InstructionStatusUpdate(u) => CemEvent::InstructionStatus(u),
            Message::FrbcTimerStatus(t) => timer(Some(t.actuator_id), t.timer_id, t.finished_at),
            Message::DdbcTimerStatus(t) => timer(Some(t.actuator_id), t.timer_id, t.finished_at),
            Message::OmbcTimerStatus(t) => timer(None, t.timer_id, t.finished_at),
            message => match kind {
                MessageKind::FrbcSystemDescription
                | MessageKind::OmbcSystemDescription
                | MessageKind::DdbcSystemDescription
                | MessageKind::PebcPowerConstraints
                | MessageKind::PebcEnergyConstraint
                | MessageKind::PpbcPowerProfileDefinition
                | MessageKind::FrbcLeakageBehaviour
                | MessageKind::FrbcUsageForecast
                | MessageKind::FrbcFillLevelTargetProfile
                | MessageKind::DdbcAverageDemandRateForecast => {
                    CemEvent::Description { kind, message }
                }
                _ => CemEvent::Status { kind, message },
            },
        });
    }

    fn sent(s: &mut CemSession, message: &Message) {
        if let Message::SelectControlType(select) = message {
            s.role.retain(|(id, _)| *id != select.message_id);
            s.role.push((select.message_id, select.control_type));
        }
    }

    /// A control type becomes active when the resource says it accepted the selection,
    /// not when the manager decided to ask — and however late it says so, because the
    /// resource is in that control type from then on.
    fn answered(s: &mut CemSession, handle: MessageHandle, accepted: bool) {
        let Some(i) = s.role.iter().position(|(id, _)| *id == handle.id) else {
            return;
        };
        let (_, control_type) = s.role.remove(i);
        if accepted {
            // The resource works through selections in order, so those before this one
            // are superseded even if their answers are still to come.
            s.role.drain(..i);
            s.select(control_type);
        }
    }

    fn enforces(options: &CemOptions, violation: &Violation) -> bool {
        options.enforce_transitions && violation.rule == rules::BLOCKED_BY_TIMER
    }
}
