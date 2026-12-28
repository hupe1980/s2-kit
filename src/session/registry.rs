//! What each side has published on a session.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::message::{Message, MessageKind};
use crate::types::common::{
    EnergyManagementRole, InstructionStatus, ResourceManagerDetails, RevokableObjects,
};
use crate::types::{Duration, Id, Timestamp, WireProfile, ddbc, frbc, ombc, pebc, ppbc};
use crate::validate::{Context, Phase, TimerState};

/// Everything either side has published on this session.
///
/// Everything here but [`details`](Self::details) and the instructions belongs to the
/// active control type and is dropped when another one is selected.
///
/// Every table is bounded, so a peer cannot grow memory by publishing: 64 constraints or
/// profiles of a kind, 16 descriptions waiting for their `valid_from`, 1024 identifiers.
/// Constraints and profiles whose validity has ended make room first.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Registry {
    /// The resource's details.
    pub details: Option<ResourceManagerDetails>,
    /// The FRBC system description in force.
    pub frbc: Option<frbc::SystemDescription>,
    /// The OMBC system description in force.
    pub ombc: Option<ombc::SystemDescription>,
    /// The DDBC system description in force.
    pub ddbc: Option<ddbc::SystemDescription>,
    /// Descriptions whose `valid_from` is still in the future, earliest first.
    pub scheduled: Vec<(Timestamp, Message)>,
    /// Power constraints published.
    pub pebc_constraints: Vec<pebc::PowerConstraints>,
    /// Energy constraints published.
    pub pebc_energy: Vec<pebc::EnergyConstraint>,
    /// Power profiles published.
    pub ppbc_profiles: Vec<ppbc::PowerProfileDefinition>,
    /// Instruction identifiers used.
    pub instructions: Vec<Id>,
    /// `(message_id, instruction_id)` for every instruction seen on this session.
    ///
    /// The commonest mistake in an `InstructionStatusUpdate` is naming the instruction's
    /// `message_id` instead of its `id`; the official `s2-example-implementations`
    /// battery does it. This table is what lets the diagnostic say so.
    pub instruction_messages: Vec<(Id, Id)>,
    /// The latest status of each instruction, as the Resource Manager reported it.
    pub instruction_statuses: Vec<(Id, InstructionStatus)>,
    /// Objects that could be revoked.
    pub published: Vec<(RevokableObjects, Id)>,
    /// The operation mode each actuator is in (`Id::NIL` for OMBC's single machine).
    pub active_modes: Vec<(Id, Id)>,
    /// When each actuator's timers finish, keyed by actuator **and** timer: a timer
    /// identifier is unique only within the description that declares it.
    pub timers: Vec<TimerState>,
    /// The present fill level, once a storage status has arrived.
    pub fill_level: Option<f64>,
}

/// What an outbound message changed, so that a refusal can take it back.
///
/// Statuses, measurements and timers are not here: they are facts about the sender, and
/// a peer that refuses to hear a state of charge does not change it.
#[derive(Debug, Default)]
pub(super) enum Effect {
    /// Nothing to take back.
    #[default]
    None,
    /// It used an instruction identifier.
    Instruction(Id),
    /// It published an object, in place of an earlier one where there was one.
    Published(Option<Box<Message>>),
    /// It asks to withdraw an object, which happens when the peer accepts it.
    Revocation(RevokableObjects, Id),
}

/// The most constraints or profiles of one kind. Each is a whole message.
const MAX_OBJECTS: usize = 64;
/// The most descriptions waiting for their `valid_from`. Each is a whole message.
const MAX_SCHEDULED: usize = 16;
/// The most entries in a table of identifiers.
pub(super) const MAX_IDS: usize = 1024;

/// Add an entry, or replace the one with the same key and return it.
fn upsert<T, K: PartialEq>(
    table: &mut Vec<T>,
    max: usize,
    value: T,
    key: impl Fn(&T) -> K,
) -> Option<T> {
    let wanted = key(&value);
    if let Some(slot) = table.iter_mut().find(|e| key(e) == wanted) {
        return Some(core::mem::replace(slot, value));
    }
    if table.len() >= max {
        // The oldest quarter at once, so that a full table is not shifted every time.
        table.drain(..(max / 4).max(1));
    }
    table.push(value);
    None
}

/// Add an object, dropping those of its kind that have expired.
fn publish<T>(
    table: &mut Vec<T>,
    value: T,
    now: Timestamp,
    id: impl Fn(&T) -> Id,
    valid_until: impl Fn(&T) -> Option<Timestamp>,
) -> Option<T> {
    table.retain(|e| valid_until(e).is_none_or(|end| end >= now));
    upsert(table, MAX_OBJECTS, value, id)
}

impl Registry {
    /// Record what a message publishes, whichever side sent it.
    ///
    /// A description whose `valid_from` is in the future is held until it is due.
    pub(super) fn record(&mut self, message: &Message, now: Timestamp) -> Effect {
        let object = message.revokable_id();
        if let Some(object) = object {
            upsert(&mut self.published, MAX_IDS, object, |o| *o);
        }
        if let (Some(id), Some(message_id)) = (message.instruction_id(), message.id()) {
            if self.instructions.len() >= MAX_IDS {
                self.forget_finished_instructions();
            }
            upsert(&mut self.instructions, MAX_IDS, id, |i| *i);
            upsert(
                &mut self.instruction_messages,
                MAX_IDS,
                (message_id, id),
                |(m, _)| *m,
            );
            return Effect::Instruction(id);
        }
        if let Message::RevokeObject(r) = message {
            return Effect::Revocation(r.object_type, r.object_id);
        }
        if let Some(at) = valid_from(message)
            && at > now
        {
            self.schedule(at, message);
            return Effect::Published(None);
        }
        let previous = self.apply(message, now);
        if object.is_some() {
            Effect::Published(previous.map(Box::new))
        } else {
            Effect::None
        }
    }

    /// An instruction the resource has finished with needs no further matching.
    fn forget_finished_instructions(&mut self) {
        let statuses = &self.instruction_statuses;
        self.instructions
            .retain(|id| !statuses.iter().any(|(i, s)| i == id && s.is_terminal()));
    }

    /// Queue a description that is not in force yet, in time order.
    fn schedule(&mut self, at: Timestamp, message: &Message) {
        // Re-sent with the same identifier it is a correction, not a second event.
        self.unschedule(message.id());
        let i = self.scheduled.partition_point(|(t, _)| *t <= at);
        self.scheduled.insert(i, (at, message.clone()));
        // The one furthest from taking effect goes first.
        self.scheduled.truncate(MAX_SCHEDULED);
    }

    fn unschedule(&mut self, message_id: Option<Id>) {
        self.scheduled.retain(|(_, m)| m.id() != message_id);
    }

    /// Make a message's contents effective now, returning the object it replaced.
    fn apply(&mut self, message: &Message, now: Timestamp) -> Option<Message> {
        match message {
            Message::ResourceManagerDetails(d) => self.details = Some((**d).clone()),
            // A new system description redefines the scope every operation-mode and
            // timer identifier lives in (`S2J schemas/Timer.id`), so what was known
            // about the old one is not knowledge about the new one.
            Message::FrbcSystemDescription(d) => {
                let previous = self.frbc.replace((**d).clone());
                self.forget_actuator_state();
                // The unit of the fill level is the storage's to choose.
                if previous.as_ref().is_none_or(|p| p.storage != d.storage) {
                    self.fill_level = None;
                }
                return previous.map(Message::from);
            }
            Message::OmbcSystemDescription(d) => {
                self.forget_actuator_state();
                return self.ombc.replace((**d).clone()).map(Message::from);
            }
            Message::DdbcSystemDescription(d) => {
                self.forget_actuator_state();
                return self.ddbc.replace((**d).clone()).map(Message::from);
            }
            Message::PebcPowerConstraints(c) => {
                let table = &mut self.pebc_constraints;
                return publish(table, (**c).clone(), now, |c| c.id, |c| c.valid_until)
                    .map(Message::from);
            }
            Message::PebcEnergyConstraint(c) => {
                let table = &mut self.pebc_energy;
                return publish(table, (**c).clone(), now, |c| c.id, |c| Some(c.valid_until))
                    .map(Message::from);
            }
            Message::PpbcPowerProfileDefinition(p) => {
                let table = &mut self.ppbc_profiles;
                return publish(table, (**p).clone(), now, |p| p.id, |p| Some(p.end_time))
                    .map(Message::from);
            }
            Message::FrbcStorageStatus(s) => self.fill_level = Some(s.present_fill_level),
            Message::FrbcActuatorStatus(s) => {
                self.set_mode(s.actuator_id, s.active_operation_mode_id);
            }
            Message::DdbcActuatorStatus(s) => {
                self.set_mode(s.actuator_id, s.active_operation_mode_id);
            }
            Message::OmbcStatus(s) => self.set_mode(Id::NIL, s.active_operation_mode_id),
            Message::FrbcTimerStatus(s) => self.set_timer(s.actuator_id, s.timer_id, s.finished_at),
            Message::DdbcTimerStatus(s) => self.set_timer(s.actuator_id, s.timer_id, s.finished_at),
            Message::OmbcTimerStatus(s) => self.set_timer(Id::NIL, s.timer_id, s.finished_at),
            Message::InstructionStatusUpdate(u) => {
                let entry = (u.instruction_id, u.status_type);
                upsert(&mut self.instruction_statuses, MAX_IDS, entry, |(i, _)| *i);
            }
            _ => {}
        }
        None
    }

    fn set_mode(&mut self, actuator: Id, mode: Id) {
        upsert(
            &mut self.active_modes,
            MAX_IDS,
            (actuator, mode),
            |(a, _)| *a,
        );
    }

    fn set_timer(&mut self, actuator: Id, timer: Id, finished_at: Timestamp) {
        let state = TimerState {
            actuator,
            timer,
            finished_at,
        };
        upsert(&mut self.timers, MAX_IDS, state, |t| (t.actuator, t.timer));
    }

    /// Forget what was known about the operation modes and timers of a description
    /// that has just been replaced or withdrawn.
    fn forget_actuator_state(&mut self) {
        self.active_modes.clear();
        self.timers.clear();
    }

    /// Put the next scheduled description into force, if it is due.
    pub(super) fn activate_next(&mut self, now: Timestamp) -> Option<MessageKind> {
        if self.next_activation()? > now {
            return None;
        }
        let (_, message) = self.scheduled.remove(0);
        self.apply(&message, now);
        Some(message.kind())
    }

    /// The earliest scheduled description still waiting.
    pub(super) fn next_activation(&self) -> Option<Timestamp> {
        self.scheduled.first().map(|(at, _)| *at)
    }

    /// Drop everything that belonged to the control type that was active.
    ///
    /// The instructions stay, so that a last status update still finds its instruction.
    pub(super) fn control_type_changed(&mut self) {
        *self = Self {
            details: self.details.take(),
            instructions: core::mem::take(&mut self.instructions),
            instruction_messages: core::mem::take(&mut self.instruction_messages),
            instruction_statuses: core::mem::take(&mut self.instruction_statuses),
            ..Self::default()
        };
    }

    /// Withdraw an object at the request of `by`. Only its publisher can: a request for
    /// the other side's object changes nothing.
    ///
    /// A system description has no `id`, so its `message_id` stands in
    /// ([`Message::revokable_id`]). A resource that published **B** and then revokes the
    /// superseded **A** must not lose **B**, so only the one named is cleared.
    ///
    /// An instruction only leaves the list of revokable objects. What becomes of it is
    /// the resource's to report.
    pub(super) fn revoke(&mut self, by: EnergyManagementRole, kind: RevokableObjects, id: Id) {
        if kind.owner() != by {
            return;
        }
        self.published.retain(|o| *o != (kind, id));
        // One that has not taken effect is the likeliest to be withdrawn.
        self.scheduled
            .retain(|(_, m)| m.revokable_id() != Some((kind, id)));
        match kind {
            RevokableObjects::PebcPowerConstraints => self.pebc_constraints.retain(|c| c.id != id),
            RevokableObjects::PebcEnergyConstraint => self.pebc_energy.retain(|c| c.id != id),
            RevokableObjects::PpbcPowerProfileDefinition => {
                self.ppbc_profiles.retain(|p| p.id != id);
            }
            RevokableObjects::FrbcSystemDescription
            | RevokableObjects::OmbcSystemDescription
            | RevokableObjects::DdbcSystemDescription => {
                self.clear_description(id);
            }
            _ => {}
        }
    }

    /// Clear the description in force if it is the one sent as `message_id`.
    fn clear_description(&mut self, message_id: Id) -> bool {
        let named = self.frbc.take_if(|d| d.message_id == message_id).is_some()
            || self.ombc.take_if(|d| d.message_id == message_id).is_some()
            || self.ddbc.take_if(|d| d.message_id == message_id).is_some();
        if named {
            self.forget_actuator_state();
        }
        named
    }

    /// Take back what a refused message had changed. Whatever has replaced it since
    /// stays: the refusal is about that one message.
    pub(super) fn undo(&mut self, message_id: Id, effect: Effect, now: Timestamp) {
        let previous = match effect {
            Effect::None | Effect::Revocation(..) => return,
            Effect::Instruction(id) => {
                self.instructions.retain(|i| *i != id);
                self.instruction_messages.retain(|(_, i)| *i != id);
                self.published.retain(|(_, i)| *i != id);
                return;
            }
            Effect::Published(previous) => previous,
        };
        self.unschedule(Some(message_id));
        let mut withdrawn = self.clear_description(message_id);
        let published = &mut self.published;
        let mut withdraw = |refused: bool, kind: RevokableObjects, id: Id| {
            if refused {
                published.retain(|o| *o != (kind, id));
                withdrawn = true;
            }
            !refused
        };
        self.pebc_constraints.retain(|c| {
            let kind = RevokableObjects::PebcPowerConstraints;
            withdraw(c.message_id == message_id, kind, c.id)
        });
        self.pebc_energy.retain(|c| {
            let kind = RevokableObjects::PebcEnergyConstraint;
            withdraw(c.message_id == message_id, kind, c.id)
        });
        self.ppbc_profiles.retain(|p| {
            let kind = RevokableObjects::PpbcPowerProfileDefinition;
            withdraw(p.message_id == message_id, kind, p.id)
        });
        // A description is published under its `message_id`.
        self.published.retain(|(_, id)| *id != message_id);
        if withdrawn && let Some(previous) = previous {
            self.record(&previous, now);
        }
    }

    /// The validation context this registry supports.
    pub(super) fn context(&self, scene: &Scene) -> Context<'_> {
        Context {
            profile: scene.profile,
            sender: Some(scene.sender),
            phase: scene.phase,
            s2_connect: scene.s2_connect,
            details: self.details.as_ref(),
            frbc: self.frbc.as_ref(),
            ombc: self.ombc.as_ref(),
            ddbc: self.ddbc.as_ref(),
            pebc_constraints: Some(&self.pebc_constraints),
            ppbc_profiles: Some(&self.ppbc_profiles),
            instructions: Some(&self.instructions),
            instruction_messages: Some(&self.instruction_messages),
            instruction_statuses: Some(&self.instruction_statuses),
            published: Some(&self.published),
            active_modes: Some(&self.active_modes),
            timers: Some(&self.timers),
            fill_level: self.fill_level,
            now: Some(scene.now),
            skew_tolerance: scene.skew_tolerance,
        }
    }
}

/// What a [`Context`] needs beyond what was published.
pub(super) struct Scene {
    pub profile: WireProfile,
    pub sender: EnergyManagementRole,
    pub phase: Phase,
    pub s2_connect: bool,
    pub now: Timestamp,
    pub skew_tolerance: Duration,
}

/// When a system description takes effect. `None` for every other message.
fn valid_from(message: &Message) -> Option<Timestamp> {
    match message {
        Message::FrbcSystemDescription(d) => Some(d.valid_from),
        Message::OmbcSystemDescription(d) => Some(d.valid_from),
        Message::DdbcSystemDescription(d) => Some(d.valid_from),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::vec;

    use super::*;
    use crate::types::common::NumberRange;

    const NOW: &str = "2024-01-01T12:00:00Z";
    const LATER: &str = "2024-01-01T13:00:00Z";

    fn at(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn description(message_id: &str, valid_from: Timestamp) -> Message {
        Message::from(frbc::SystemDescription {
            message_id: Id::parse(message_id).unwrap(),
            valid_from,
            actuators: vec![],
            storage: frbc::StorageDescription {
                diagnostic_label: None,
                fill_level_label: None,
                provides_leakage_behaviour: false,
                provides_fill_level_target_profile: false,
                provides_usage_forecast: false,
                fill_level_range: NumberRange::new(0.0, 100.0),
            },
        })
    }

    fn constraints(message_id: &str, id: &str, valid_until: &str) -> Message {
        Message::from(pebc::PowerConstraints {
            message_id: Id::parse(message_id).unwrap(),
            id: Id::parse(id).unwrap(),
            valid_from: at("2024-01-01T10:00:00Z"),
            valid_until: Some(at(valid_until)),
            consequence_type: pebc::PowerEnvelopeConsequenceType::Vanish,
            allowed_limit_ranges: vec![],
        })
    }

    fn in_force(registry: &Registry) -> Option<Id> {
        registry.frbc.as_ref().map(|d| d.message_id)
    }

    fn revoke_description(registry: &mut Registry, id: &'static str) {
        let kind = RevokableObjects::FrbcSystemDescription;
        registry.revoke(kind.owner(), kind, Id::new_const(id));
    }

    #[test]
    fn a_description_valid_in_the_future_waits_its_turn() {
        let mut registry = Registry::default();
        registry.record(&description("sd-a", at(LATER)), at(NOW));
        assert_eq!(in_force(&registry), None);
        assert_eq!(registry.next_activation(), Some(at(LATER)));
        assert_eq!(registry.activate_next(at("2024-01-01T12:59:59Z")), None);

        assert_eq!(
            registry.activate_next(at(LATER)),
            Some(MessageKind::FrbcSystemDescription)
        );
        assert_eq!(in_force(&registry), Some(Id::new_const("sd-a")));
        assert_eq!(registry.next_activation(), None);
    }

    #[test]
    fn revoking_a_superseded_description_leaves_the_live_one_alone() {
        let mut registry = Registry::default();
        registry.record(&description("sd-a", at(NOW)), at(NOW));
        registry.record(&description("sd-b", at(NOW)), at(NOW));

        revoke_description(&mut registry, "sd-a");
        assert_eq!(in_force(&registry), Some(Id::new_const("sd-b")));
        revoke_description(&mut registry, "sd-b");
        assert_eq!(in_force(&registry), None);
    }

    #[test]
    fn revoking_a_description_that_has_not_taken_effect_cancels_it() {
        let mut registry = Registry::default();
        registry.record(&description("sd-a", at(LATER)), at(NOW));
        revoke_description(&mut registry, "sd-a");
        assert_eq!(registry.next_activation(), None);
        assert_eq!(registry.activate_next(at(LATER)), None);
        assert_eq!(in_force(&registry), None);
    }

    #[test]
    fn only_the_publisher_can_revoke() {
        let mut registry = Registry::default();
        registry.record(&constraints("m1", "pc1", LATER), at(NOW));
        let (kind, id) = (RevokableObjects::PebcPowerConstraints, Id::new_const("pc1"));

        registry.revoke(EnergyManagementRole::Cem, kind, id);
        assert_eq!(registry.pebc_constraints.len(), 1);
        assert_eq!(registry.published, vec![(kind, id)]);

        registry.revoke(EnergyManagementRole::Rm, kind, id);
        assert!(registry.pebc_constraints.is_empty());
        assert!(registry.published.is_empty());
    }

    #[test]
    fn the_queue_of_future_descriptions_keeps_the_soonest() {
        let mut registry = Registry::default();
        let minute = |n: u64| at(NOW).checked_add(Duration::from_secs(n * 60)).unwrap();
        for n in (1..=100).rev() {
            registry.record(&description(&format!("d-{n}"), minute(n)), at(NOW));
        }
        assert_eq!(registry.scheduled.len(), MAX_SCHEDULED);
        assert_eq!(registry.next_activation(), Some(minute(1)));
        assert_eq!(
            registry.scheduled.last().map(|(at, _)| *at),
            Some(minute(MAX_SCHEDULED as u64))
        );
    }

    #[test]
    fn re_announcing_a_future_description_corrects_it() {
        let mut registry = Registry::default();
        let corrected = at("2024-01-01T14:00:00Z");
        registry.record(&description("sd-a", at(LATER)), at(NOW));
        registry.record(&description("sd-a", corrected), at(NOW));
        assert_eq!(registry.scheduled.len(), 1);
        assert_eq!(registry.next_activation(), Some(corrected));
    }

    #[test]
    fn two_actuators_may_share_a_timer_identifier() {
        // `S2J schemas/Timer.id` is unique within one actuator's description only.
        let mut registry = Registry::default();
        for (actuator, finished_at) in [("a1", LATER), ("a2", NOW)] {
            let status = frbc::TimerStatus {
                message_id: Id::new_const("m1"),
                timer_id: Id::new_const("timer1"),
                actuator_id: Id::new_const(actuator),
                finished_at: at(finished_at),
            };
            registry.record(&Message::from(status), at(NOW));
        }
        let known: Vec<_> = registry
            .timers
            .iter()
            .map(|t| (t.actuator.as_str(), t.finished_at))
            .collect();
        assert_eq!(known, [("a1", at(LATER)), ("a2", at(NOW))]);
    }

    #[test]
    fn publishing_replaces_the_same_object_and_drops_expired_ones() {
        let mut registry = Registry::default();
        registry.record(&constraints("m0", "old", "2024-01-01T11:00:00Z"), at(NOW));
        registry.record(&constraints("m1", "pc1", LATER), at(NOW));
        registry.record(&constraints("m2", "pc1", "2024-01-01T14:00:00Z"), at(NOW));
        let left: Vec<_> = registry
            .pebc_constraints
            .iter()
            .map(|c| (c.id.as_str(), c.message_id.as_str()))
            .collect();
        assert_eq!(left, [("pc1", "m2")]);
    }

    #[test]
    fn a_refused_object_gives_way_to_the_one_it_replaced() {
        let mut registry = Registry::default();
        registry.record(&constraints("m1", "pc1", LATER), at(NOW));
        let effect = registry.record(&constraints("m2", "pc1", LATER), at(NOW));
        registry.undo(Id::new_const("m2"), effect, at(NOW));
        assert_eq!(registry.pebc_constraints.len(), 1);
        assert_eq!(registry.pebc_constraints[0].message_id, Id::new_const("m1"));
        assert_eq!(registry.published.len(), 1);
    }
}
