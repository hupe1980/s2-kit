//! What only a Resource Manager does.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use super::engine::{Config, Role, Session, hooks::Hooks};
use super::event::session_event;
use super::registry::MAX_IDS;
use super::state::{CloseReason, MessageHandle, SendError};
use crate::message::{Message, MessageKind};
use crate::model::{Explanation, explain};
use crate::types::common::{
    Consequence, ControlType, EnergyManagementRole, InstructionStatus, InstructionStatusUpdate,
    ReceptionStatusValues, ResourceManagerDetails, RevokableObjects, SessionRequestType,
};
use crate::types::{Duration, Id, ProtocolVersion, Timestamp, WireProfile};
use crate::validate::{Phase, Report};

/// The Resource Manager's side: describes a device and carries out instructions.
#[derive(Debug, Clone, Copy)]
pub struct Rm;

/// A Resource Manager's side of one S2 session.
///
/// ```
/// use s2_kit::prelude::*;
///
/// # let details = ResourceManagerDetails::builder()
/// #     .resource_id(Id::parse("battery-1").unwrap())
/// #     .roles(vec![Role::new(RoleType::EnergyStorage, Commodity::Electricity)])
/// #     .instruction_processing_delay(Duration::from_millis(500))
/// #     .available_control_types(vec![ControlType::FillRateBasedControl])
/// #     .provides_forecast(false)
/// #     .provides_power_measurement_types(vec![CommodityQuantity::ElectricPowerL1])
/// #     .build();
/// let now: Timestamp = "2024-01-01T12:00:00Z".parse().unwrap();
/// let mut rm = RmSession::new(RmConfig::default(), details);
/// rm.open(now);
///
/// let hello = rm.poll_transmit().unwrap();
/// assert_eq!(hello.kind, MessageKind::Handshake);
/// ```
pub type RmSession = Session<Rm>;

/// How an [`RmSession`] behaves.
pub type RmConfig = Config<Rm>;

/// The settings only a Resource Manager has.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct RmOptions {
    /// How many instructions may wait for their `execution_time`, or `None` to hand
    /// every instruction over on receipt.
    ///
    /// Set with [`RmConfig::scheduling`], which says what changes.
    pub max_scheduled: Option<usize>,
}

impl RmConfig {
    /// Hold each instruction until its `execution_time`, keeping at most `max` waiting.
    ///
    /// S2: "When to start. In the past means as soon as possible." With this on:
    ///
    /// - [`RmEvent::Instruction`] is not emitted. The session answers `ACCEPTED` on
    ///   receipt and queues the instruction.
    /// - When it is due, the session answers `STARTED` and emits [`RmEvent::Due`],
    ///   explained against what is in force then. A past `execution_time` is due at once.
    /// - One that cannot be carried out when it is due — a timer still runs, or its
    ///   operation mode is gone — is answered `REJECTED`. So is a future instruction
    ///   beyond `max`. Both are reported as [`RmEvent::InstructionRejected`].
    /// - A `RevokeObject` for a waiting instruction removes it and answers `REVOKED`.
    ///   Aborting a started one is the application's call.
    /// - When the CEM selects another control type, the waiting ones are answered
    ///   `ABORTED`. The end of the session drops them.
    ///
    /// [`poll_timeout`](RmSession::poll_timeout) includes the next due time. `max` is
    /// capped at 512, half the instruction identifiers a session remembers.
    #[must_use]
    pub fn scheduling(mut self, max: usize) -> Self {
        self.options.max_scheduled = Some(max.min(MAX_IDS / 2));
        self
    }
}

/// An instruction the Customer Energy Manager sent, already acknowledged and already
/// resolved against the description this session published.
///
/// A Resource Manager never has to look an identifier up: it is handed the actuator, the
/// operation mode, the factor, the power that factor implies and the timers in the way.
#[derive(Debug, Clone, PartialEq)]
pub struct Instructed {
    /// The instruction's own identifier — what an [`InstructionStatusUpdate`] names.
    pub id: Id,
    /// Which kind of instruction it is.
    pub kind: MessageKind,
    /// The message itself, for anything the explanation does not cover.
    pub message: Message,
    /// What it means.
    pub explanation: Explanation,
}

session_event! {
    /// Something a Resource Manager's application needs to know about.
    RmEvent {
        /// An instruction arrived, was acknowledged, and resolved.
        ///
        /// Not emitted with [`RmConfig::scheduling`], which emits [`Due`](Self::Due) when
        /// the instruction's time comes instead.
        Instruction(Box<Instructed>),
        /// A scheduled instruction is due: carry it out now. The session has already
        /// answered `STARTED`. Only with [`RmConfig::scheduling`].
        Due(Box<Instructed>),
        /// The session answered an instruction `REJECTED`: the queue was full, or the
        /// explanation says it cannot be carried out. Only with [`RmConfig::scheduling`].
        InstructionRejected(Box<Instructed>),
    }
}

/// What a Resource Manager's session remembers beyond the engine.
#[derive(Debug)]
pub struct RmState {
    details: ResourceManagerDetails,
    /// Accepted instructions not yet due, earliest first. Empty unless scheduling.
    waiting: Vec<Instructed>,
}

impl RmSession {
    /// A session for one resource, not yet opened.
    #[must_use]
    pub fn new(config: RmConfig, details: ResourceManagerDetails) -> Self {
        let waiting = Vec::new();
        Self::with_role(config, RmState { details, waiting })
    }

    /// The instructions waiting for their `execution_time`, earliest first.
    ///
    /// Always empty without [`RmConfig::scheduling`]. Each explanation is the one
    /// computed on receipt; [`RmEvent::Due`] carries a fresh one.
    pub fn scheduled(&self) -> impl ExactSizeIterator<Item = &Instructed> {
        self.role.waiting.iter()
    }

    /// Describe the resource again, because it changed or because the CEM refused the
    /// first description. The session sends the details given to [`new`](Self::new)
    /// itself; the `message_id` in `details` is replaced.
    pub fn describe(
        &mut self,
        mut details: ResourceManagerDetails,
        now: Timestamp,
    ) -> Result<MessageHandle, SendError> {
        details.message_id = self.next_message_id();
        let handle = self.send(details.clone(), now)?;
        self.role.details = details;
        Ok(handle)
    }

    /// Report what became of an instruction.
    ///
    /// The second of the two answers an instruction gets: the reception status said the
    /// message was read, this says what the household did about it.
    pub fn instruction_status(
        &mut self,
        instruction_id: Id,
        status: InstructionStatus,
        now: Timestamp,
    ) -> Result<MessageHandle, SendError> {
        let message = self.status_update(instruction_id, status, now);
        self.send(message, now)
    }

    fn status_update(&mut self, id: Id, status: InstructionStatus, now: Timestamp) -> Message {
        Message::from(InstructionStatusUpdate {
            message_id: self.next_message_id(),
            instruction_id: id,
            status_type: status,
            timestamp: now,
        })
    }

    /// Send a status on the scheduler's behalf.
    ///
    /// Cannot fail in practice: the queue exists only while a control type is active,
    /// holds fewer identifiers than the registry, and statuses only move forward.
    fn answer(&mut self, id: Id, status: InstructionStatus, now: Timestamp) {
        let message = self.status_update(id, status, now);
        let sent = self.dispatch(&message, now);
        debug_assert!(sent.is_ok(), "{sent:?}");
    }

    /// Accept an instruction and hold it until it is due, or start it now.
    fn schedule(&mut self, instructed: Instructed, max: usize, now: Timestamp) {
        let at = instructed.explanation.execution_time;
        if at <= now {
            // "In the past means as soon as possible."
            if instructed.explanation.is_actionable() {
                self.answer(instructed.id, InstructionStatus::Accepted, now);
            }
            self.start(instructed, now);
        } else if self.role.waiting.len() >= max {
            self.reject(instructed, now);
        } else {
            self.answer(instructed.id, InstructionStatus::Accepted, now);
            // After any waiting for the same instant: ties run in arrival order.
            let waiting = &mut self.role.waiting;
            let i = waiting.partition_point(|p| p.explanation.execution_time <= at);
            waiting.insert(i, instructed);
        }
    }

    /// Hand a due instruction to the application, or reject it if it cannot be done.
    fn start(&mut self, instructed: Instructed, now: Timestamp) {
        if instructed.explanation.is_actionable() {
            self.answer(instructed.id, InstructionStatus::Started, now);
            self.say(RmEvent::Due(Box::new(instructed)));
        } else {
            self.reject(instructed, now);
        }
    }

    fn reject(&mut self, instructed: Instructed, now: Timestamp) {
        self.answer(instructed.id, InstructionStatus::Rejected, now);
        self.say(RmEvent::InstructionRejected(Box::new(instructed)));
    }
}

impl Role for Rm {
    const ROLE: EnergyManagementRole = EnergyManagementRole::Rm;
    type Event = RmEvent;
    type Options = RmOptions;
}

impl Hooks for Rm {
    const PEER: EnergyManagementRole = EnergyManagementRole::Cem;
    type State = RmState;

    fn connected(s: &mut RmSession, now: Timestamp) {
        let mut details = s.role.details.clone();
        details.message_id = s.next_message_id();
        s.transmit_own(details, now);
    }

    fn handshake(s: &mut RmSession, message: &Message, now: Timestamp) {
        let Message::HandshakeResponse(response) = message else {
            return;
        };
        let selected = response.selected_protocol_version.clone();
        // Canonical comparison, not `==`: a CEM built on S2 Connect answers `v1.0.0`
        // where an S2 JSON handshake writes `1.0.0`, and the two are one version.
        let offered = s.config.versions.iter().any(|v| v.matches(&selected));
        match selected.wire_profile().filter(|_| offered) {
            Some(profile) => s.connect(selected, profile, now),
            None => s.close_with(CloseReason::UnsupportedVersion { selected }),
        }
    }

    fn accepting(s: &mut RmSession, message: &Message, now: Timestamp) {
        // Before the acknowledgement: once the CEM has read that, it is in the new
        // control type and may no longer accept a status about the old one.
        if let Message::SelectControlType(select) = message
            && Phase::selected(select.control_type) != s.state().phase()
        {
            for instructed in core::mem::take(&mut s.role.waiting) {
                s.answer(instructed.id, InstructionStatus::Aborted, now);
            }
        }
    }

    fn accepted(s: &mut RmSession, message: Message, now: Timestamp) {
        let Some(explanation) = explain(&message, &s.context(Self::PEER, now)) else {
            return;
        };
        let instructed = Instructed {
            id: explanation.instruction_id,
            kind: message.kind(),
            message,
            explanation,
        };
        match s.config.options.max_scheduled {
            Some(max) => s.schedule(instructed, max, now),
            None => s.say(RmEvent::Instruction(Box::new(instructed))),
        }
    }

    fn revoked(s: &mut RmSession, object: (RevokableObjects, Id), now: Timestamp) {
        let waiting = &mut s.role.waiting;
        if let Some(i) = waiting
            .iter()
            .position(|p| p.message.revokable_id() == Some(object))
        {
            waiting.remove(i);
            s.answer(object.1, InstructionStatus::Revoked, now);
        }
    }

    fn next_due(s: &RmSession) -> Option<Timestamp> {
        s.role.waiting.first().map(|p| p.explanation.execution_time)
    }

    fn run_next(s: &mut RmSession, now: Timestamp) {
        let mut instructed = s.role.waiting.remove(0);
        if let Some(fresh) = explain(&instructed.message, &s.context(Self::PEER, now)) {
            instructed.explanation = fresh;
        }
        s.start(instructed, now);
    }

    fn control_type_ended(s: &mut RmSession) {
        s.role.waiting.clear();
    }
}
