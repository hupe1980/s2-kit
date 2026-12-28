//! [`Validate`] for every message.
//!
//! Rules that need nothing but the message run with an empty [`Context`]; rules that need
//! the session run only when it supplies what they need, so the same code validates a lone
//! JSON file and a live conversation.

use alloc::vec::Vec;

use super::{
    Context, ModeCheck, Path, Quantities, Report, Validate, abnormal_only, bounded, check_band,
    check_contiguous, check_envelope, check_factor, check_finite, check_mode_change,
    check_observed, check_percentiles, check_range, check_scheduled, check_transitions,
    check_unique_ids, check_unique_quantities, check_unordered, rules,
};
use crate::message::Message;
use crate::types::common::{
    Commodity, ControlType, EnergyManagementRole, Handshake, HandshakeResponse,
    InstructionStatusUpdate, NumberRange, PowerForecast, PowerForecastValue, PowerMeasurement,
    PowerRange, ReceptionStatus, ResourceManagerDetails, RevokableObjects, RevokeObject, Role,
    SelectControlType, SessionRequest, Transition,
};
use crate::types::{Duration, Id, Timestamp, ddbc, frbc, ombc, pebc, ppbc};

impl Validate for Message {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        if !check_envelope(self.kind(), path, ctx, out) {
            return;
        }
        match self {
            Message::Handshake(m) => m.validate_at(path, ctx, out),
            Message::HandshakeResponse(m) => m.validate_at(path, ctx, out),
            Message::ResourceManagerDetails(m) => m.validate_at(path, ctx, out),
            Message::SelectControlType(m) => m.validate_at(path, ctx, out),
            Message::SessionRequest(m) => m.validate_at(path, ctx, out),
            Message::ReceptionStatus(m) => m.validate_at(path, ctx, out),
            Message::InstructionStatusUpdate(m) => m.validate_at(path, ctx, out),
            Message::PowerMeasurement(m) => m.validate_at(path, ctx, out),
            Message::PowerForecast(m) => m.validate_at(path, ctx, out),
            Message::RevokeObject(m) => m.validate_at(path, ctx, out),
            Message::PebcPowerConstraints(m) => m.validate_at(path, ctx, out),
            Message::PebcEnergyConstraint(m) => m.validate_at(path, ctx, out),
            Message::PebcInstruction(m) => m.validate_at(path, ctx, out),
            Message::PpbcPowerProfileDefinition(m) => m.validate_at(path, ctx, out),
            Message::PpbcPowerProfileStatus(m) => m.validate_at(path, ctx, out),
            Message::PpbcScheduleInstruction(m) => m.validate_at(path, ctx, out),
            Message::PpbcStartInterruptionInstruction(m) => m.validate_at(path, ctx, out),
            Message::PpbcEndInterruptionInstruction(m) => m.validate_at(path, ctx, out),
            Message::OmbcSystemDescription(m) => m.validate_at(path, ctx, out),
            Message::OmbcStatus(m) => m.validate_at(path, ctx, out),
            Message::OmbcTimerStatus(m) => m.validate_at(path, ctx, out),
            Message::OmbcInstruction(m) => m.validate_at(path, ctx, out),
            Message::FrbcSystemDescription(m) => m.validate_at(path, ctx, out),
            Message::FrbcStorageStatus(m) => m.validate_at(path, ctx, out),
            Message::FrbcActuatorStatus(m) => m.validate_at(path, ctx, out),
            Message::FrbcTimerStatus(m) => m.validate_at(path, ctx, out),
            Message::FrbcLeakageBehaviour(m) => m.validate_at(path, ctx, out),
            Message::FrbcUsageForecast(m) => m.validate_at(path, ctx, out),
            Message::FrbcFillLevelTargetProfile(m) => m.validate_at(path, ctx, out),
            Message::FrbcInstruction(m) => m.validate_at(path, ctx, out),
            Message::DdbcSystemDescription(m) => m.validate_at(path, ctx, out),
            Message::DdbcActuatorStatus(m) => m.validate_at(path, ctx, out),
            Message::DdbcTimerStatus(m) => m.validate_at(path, ctx, out),
            Message::DdbcAverageDemandRateForecast(m) => m.validate_at(path, ctx, out),
            Message::DdbcPresentDemandStatus(m) => m.validate_at(path, ctx, out),
            Message::DdbcInstruction(m) => m.validate_at(path, ctx, out),
        }
    }
}

// ---------------------------------------------------------------------------
// Shared pieces
// ---------------------------------------------------------------------------

/// The items of a `power_ranges` array; its length is checked where the owner is known.
fn check_power_ranges(ranges: &[PowerRange], path: Path<'_>, out: &mut Report) {
    let at = path.child("power_ranges");
    check_unique_quantities(ranges.iter().map(|r| r.commodity_quantity), at, out);
    for (i, range) in ranges.iter().enumerate() {
        check_finite(
            range.start_of_range,
            at.index(i).child("start_of_range"),
            out,
        );
        check_finite(range.end_of_range, at.index(i).child("end_of_range"), out);
    }
}

fn check_forecast_values(values: &[PowerForecastValue], path: Path<'_>, out: &mut Report) {
    let at = path.child("power_values");
    check_unique_quantities(values.iter().map(|v| v.commodity_quantity), at, out);
    for (i, value) in values.iter().enumerate() {
        check_percentiles(&value.bands_ascending(), at.index(i), out);
    }
}

/// `S2J messages/ResourceManagerDetails.currency`: "Mandatory if cost information is
/// published."
fn check_currency(publishes_costs: bool, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
    if publishes_costs && ctx.details.is_some_and(|d| d.currency.is_none()) {
        out.push(
            rules::CURRENCY_REQUIRED,
            path,
            "costs are published but the ResourceManagerDetails declared no currency",
        );
    }
}

fn any_transition_costs(transitions: &[Transition]) -> bool {
    transitions.iter().any(|t| t.transition_costs.is_some())
}

/// The commodities an actuator supports, each once.
struct Commodities(Vec<Commodity>);

impl Commodities {
    fn check(listed: &[Commodity], path: Path<'_>, out: &mut Report) -> Self {
        let mut distinct = Vec::new();
        for (i, commodity) in listed.iter().enumerate() {
            if distinct.contains(commodity) {
                out.push(
                    rules::DUPLICATE_SUPPORTED_COMMODITY,
                    path.index(i),
                    format_args!(
                        "{commodity:?} is already in this actuator's supported commodities"
                    ),
                );
            } else {
                distinct.push(*commodity);
            }
        }
        Self(distinct)
    }

    /// Every one of them should appear in the power ranges of every operation mode, or a
    /// CEM cannot work out that commodity's power.
    ///
    /// `s2-python` also refuses a commodity that appears twice. Not checked here: a
    /// three-phase actuator legitimately publishes `L1`, `L2` and `L3`, three quantities of
    /// one commodity.
    fn check_covered(&self, ranges: &[PowerRange], path: Path<'_>, out: &mut Report) {
        for commodity in &self.0 {
            if !ranges
                .iter()
                .any(|r| r.commodity_quantity.commodity() == *commodity)
            {
                out.push(
                    rules::COMMODITY_WITHOUT_POWER_RANGE,
                    path.child("power_ranges"),
                    format_args!(
                        "the actuator supports {commodity:?} but this operation mode \
                         publishes no power range for it"
                    ),
                );
            }
        }
    }
}

/// An identifier that names nothing in the description it refers to.
fn unknown(rule: super::RuleId, id: Id, what: &str, path: Path<'_>, out: &mut Report) {
    out.push_related(rule, path, format_args!("{id} is not {what}"), [id]);
}

/// The fields OMBC.Status, FRBC.ActuatorStatus and DDBC.ActuatorStatus share.
struct ModeStatus {
    /// [`Id::NIL`] for OMBC, which has a single machine.
    actuator: Id,
    factor: f64,
    previous_mode: Option<Id>,
    transition_timestamp: Option<Timestamp>,
}

impl Validate for ModeStatus {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        check_factor(self.factor, path.child("operation_mode_factor"), out);
        if let Some(at) = self.transition_timestamp {
            check_observed(at, path.child("transition_timestamp"), ctx, out);
        }
        // Per actuator: the first status of the second actuator is still a first status.
        if ctx.active_mode_of(&self.actuator).is_none() {
            return;
        }
        if self.previous_mode.is_none() {
            out.push(
                rules::PREVIOUS_MODE_MISSING,
                path,
                "this is not the first status, so previous_operation_mode_id should be present",
            );
        }
        if self.transition_timestamp.is_none() {
            out.push(
                rules::TRANSITION_TIME_MISSING,
                path,
                "this is not the first status, so transition_timestamp should be present",
            );
        }
    }
}

/// What every instruction has: an identifier of its own and a moment to execute.
fn check_instruction(
    id: Id,
    execution_time: Timestamp,
    path: Path<'_>,
    ctx: &Context<'_>,
    out: &mut Report,
) {
    check_scheduled(execution_time, path.child("execution_time"), ctx, out);
    if ctx.instructions.is_some_and(|sent| sent.contains(&id)) {
        out.push_related(
            rules::DUPLICATE_INSTRUCTION_ID,
            path.child("id"),
            format_args!("instruction {id} has already been sent on this session"),
            [id],
        );
    }
}

// ---------------------------------------------------------------------------
// Common messages
// ---------------------------------------------------------------------------

impl Validate for Handshake {
    fn validate_at(&self, path: Path<'_>, _ctx: &Context<'_>, out: &mut Report) {
        if let Some(versions) = &self.supported_protocol_versions {
            bounded!(
                versions,
                "Handshake",
                "supported_protocol_versions",
                path,
                out
            );
        } else if self.role == EnergyManagementRole::Rm {
            out.push(
                rules::ROLE_REQUIRED_FIELD,
                path.child("supported_protocol_versions"),
                "a Resource Manager must list the protocol versions it supports; \
                 the field is optional only for a CEM",
            );
        }
    }
}

impl Validate for HandshakeResponse {
    fn validate_at(&self, _path: Path<'_>, _ctx: &Context<'_>, _out: &mut Report) {}
}

impl Validate for SessionRequest {
    fn validate_at(&self, _path: Path<'_>, _ctx: &Context<'_>, _out: &mut Report) {}
}

impl Validate for ReceptionStatus {
    fn validate_at(&self, _path: Path<'_>, _ctx: &Context<'_>, _out: &mut Report) {}
}

impl Validate for ResourceManagerDetails {
    fn validate_at(&self, path: Path<'_>, _ctx: &Context<'_>, out: &mut Report) {
        let types = &self.provides_power_measurement_types;
        bounded!(self.roles, "ResourceManagerDetails", "roles", path, out);
        bounded!(
            self.available_control_types,
            "ResourceManagerDetails",
            "available_control_types",
            path,
            out
        );
        bounded!(
            types,
            "ResourceManagerDetails",
            "provides_power_measurement_types",
            path,
            out
        );

        // The pair, not the commodity alone: a battery is storage, load and generator for
        // electricity (erratum E30). There are twelve pairs, so `seen` stays short.
        let mut seen: Vec<Role> = Vec::new();
        for (i, role) in self.roles.iter().enumerate() {
            if seen.contains(role) {
                out.push(
                    rules::DUPLICATE_ROLE,
                    path.child("roles").index(i),
                    format_args!(
                        "{:?} is already declared for {:?} in this resource",
                        role.role, role.commodity
                    ),
                );
            } else {
                seen.push(*role);
            }
        }

        if self
            .available_control_types
            .contains(&ControlType::NoSelection)
        {
            out.push(
                rules::NO_SELECTION_OFFERED,
                path.child("available_control_types"),
                "NO_SELECTION is the absence of a control type, not one a resource can offer",
            );
        }

        check_unique_quantities(
            types.iter().copied(),
            path.child("provides_power_measurement_types"),
            out,
        );
    }
}

impl Validate for SelectControlType {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        if let Some(details) = ctx.details
            && self.control_type != ControlType::NoSelection
            && !details.available_control_types.contains(&self.control_type)
        {
            out.push(
                rules::CONTROL_TYPE_NOT_OFFERED,
                path.child("control_type"),
                format_args!(
                    "{:?} is not one of the control types this resource offers",
                    self.control_type
                ),
            );
        }
    }
}

impl Validate for PowerMeasurement {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        bounded!(self.values, "PowerMeasurement", "values", path, out);
        let at = path.child("values");
        check_unique_quantities(self.values.iter().map(|v| v.commodity_quantity), at, out);
        check_observed(
            self.measurement_timestamp,
            path.child("measurement_timestamp"),
            ctx,
            out,
        );
        for (i, value) in self.values.iter().enumerate() {
            check_finite(value.value, at.index(i).child("value"), out);
            if ctx.details.is_some_and(|d| {
                !d.provides_power_measurement_types
                    .contains(&value.commodity_quantity)
            }) {
                out.push(
                    rules::MEASUREMENT_NOT_OFFERED,
                    at.index(i).child("commodity_quantity"),
                    format_args!(
                        "{:?} is not among the quantities this resource said it measures",
                        value.commodity_quantity
                    ),
                );
            }
        }
    }
}

impl Validate for PowerForecast {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        bounded!(self.elements, "PowerForecast", "elements", path, out);
        check_scheduled(self.start_time, path.child("start_time"), ctx, out);
        let elements = path.child("elements");
        for (i, element) in self.elements.iter().enumerate() {
            let at = elements.index(i);
            bounded!(
                element.power_values,
                "PowerForecastElement",
                "power_values",
                at,
                out
            );
            check_forecast_values(&element.power_values, at, out);
        }
        if ctx.details.is_some_and(|d| !d.provides_forecast) {
            out.push(
                rules::FORECAST_NOT_OFFERED,
                path,
                "this resource said provides_forecast is false",
            );
        }
    }
}

impl Validate for InstructionStatusUpdate {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        check_observed(self.timestamp, path.child("timestamp"), ctx, out);

        let id = self.instruction_id;
        if ctx.instructions.is_some_and(|sent| !sent.contains(&id)) {
            // Echoing the instruction's `message_id` instead of its `id` is the commonest
            // mistake here, so it is worth naming.
            let echoed = ctx
                .instruction_messages
                .unwrap_or_default()
                .iter()
                .find(|(message_id, _)| *message_id == id);
            let at = path.child("instruction_id");
            match echoed {
                Some((_, instruction)) => out.push_related(
                    rules::UNKNOWN_INSTRUCTION,
                    at,
                    format_args!(
                        "{id} is the message_id of the instruction whose id is {instruction}; \
                         instruction_id must be the instruction's own id"
                    ),
                    [id],
                ),
                None => out.push_related(
                    rules::UNKNOWN_INSTRUCTION,
                    at,
                    format_args!("{id} was never sent on this session"),
                    [id],
                ),
            }
        }

        if let Some((_, previous)) = ctx
            .instruction_statuses
            .unwrap_or_default()
            .iter()
            .find(|(known, _)| *known == id)
            && self.status_type.progress_rank() < previous.progress_rank()
        {
            out.push_related(
                rules::STATUS_REGRESSION,
                path.child("status_type"),
                format_args!(
                    "{:?} comes after {:?}, which is already terminal or further along",
                    self.status_type, previous
                ),
                [id],
            );
        }
    }
}

impl Validate for RevokeObject {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        let owner = self.object_type.owner();
        if let Some(sender) = ctx.sender
            && owner != sender
        {
            out.push(
                rules::REVOKE_ROLE_MISMATCH,
                path.child("object_type"),
                format_args!(
                    "{:?} is published by the {owner:?}, so the {sender:?} cannot revoke it",
                    self.object_type
                ),
            );
        }
        if ctx.published.is_some_and(|published| {
            !published
                .iter()
                .any(|(t, id)| *t == self.object_type && *id == self.object_id)
        }) {
            out.push_related(
                rules::REVOKE_UNKNOWN,
                path,
                format_args!(
                    "no {:?} with identifier {} was published on this session",
                    self.object_type, self.object_id
                ),
                [self.object_id],
            );
        }
    }
}

// ---------------------------------------------------------------------------
// FRBC
// ---------------------------------------------------------------------------

impl Validate for frbc::SystemDescription {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        bounded!(
            self.actuators,
            "FRBC.SystemDescription",
            "actuators",
            path,
            out
        );
        check_scheduled(self.valid_from, path.child("valid_from"), ctx, out);
        let actuators = path.child("actuators");
        check_unique_ids(
            self.actuators.iter().map(|a| &a.id),
            "the Resource Manager",
            actuators,
            out,
        );
        for (i, actuator) in self.actuators.iter().enumerate() {
            actuator.validate_at(actuators.index(i), ctx, out);
        }
        // The CEM is expected to keep the fill level in this range; unlike for a band,
        // nothing says which end comes first.
        check_unordered(
            self.storage.fill_level_range,
            path.child("storage").child("fill_level_range"),
            out,
        );
        let costs = self.actuators.iter().any(|a| {
            any_transition_costs(&a.transitions)
                || a.operation_modes
                    .iter()
                    .flat_map(|m| &m.elements)
                    .any(|e| e.running_costs.is_some())
        });
        check_currency(costs, path, ctx, out);
    }
}

impl Validate for frbc::ActuatorDescription {
    fn validate_at(&self, path: Path<'_>, _ctx: &Context<'_>, out: &mut Report) {
        bounded!(
            self.operation_modes,
            "FRBC.ActuatorDescription",
            "operation_modes",
            path,
            out
        );
        bounded!(
            self.supported_commodities,
            "FRBC.ActuatorDescription",
            "supported_commodities",
            path,
            out
        );
        bounded!(
            self.transitions,
            "FRBC.ActuatorDescription",
            "transitions",
            path,
            out
        );
        bounded!(self.timers, "FRBC.ActuatorDescription", "timers", path, out);
        let commodities = Commodities::check(
            &self.supported_commodities,
            path.child("supported_commodities"),
            out,
        );
        let modes = path.child("operation_modes");
        let machine = Machine {
            timers: &self.timers,
            transitions: &self.transitions,
            scope: "this actuator",
            references: rules::FRBC_TRANSITION_REFERENCES,
        };
        machine.check(self.operation_modes.iter().map(|m| &m.id), path, out);

        for (i, mode) in self.operation_modes.iter().enumerate() {
            let at = modes.index(i);
            bounded!(mode.elements, "FRBC.OperationMode", "elements", at, out);
            let elements = at.child("elements");
            for (k, element) in mode.elements.iter().enumerate() {
                let at = elements.index(k);
                check_band(element.fill_level_range, at.child("fill_level_range"), out);
                check_unordered(element.fill_rate, at.child("fill_rate"), out);
                bounded!(
                    element.power_ranges,
                    "FRBC.OperationModeElement",
                    "power_ranges",
                    at,
                    out
                );
                check_power_ranges(&element.power_ranges, at, out);
                if let Some(costs) = element.running_costs {
                    check_unordered(costs, at.child("running_costs"), out);
                }
                commodities.check_covered(&element.power_ranges, at, out);
            }
            check_contiguous(
                mode.elements.iter().map(|e| e.fill_level_range),
                rules::FRBC_ELEMENTS_CONTIGUOUS,
                elements,
                out,
            );
        }
    }
}

/// The timers and transitions an OMBC system, an FRBC actuator and a DDBC actuator each
/// have beside their operation modes.
struct Machine<'a> {
    timers: &'a [crate::types::common::Timer],
    transitions: &'a [Transition],
    scope: &'static str,
    references: super::RuleId,
}

impl Machine<'_> {
    fn check<'i>(&self, modes: impl Iterator<Item = &'i Id>, path: Path<'_>, out: &mut Report) {
        let modes = check_unique_ids(modes, self.scope, path.child("operation_modes"), out);
        let timers = check_unique_ids(
            self.timers.iter().map(|t| &t.id),
            self.scope,
            path.child("timers"),
            out,
        );
        let at = path.child("transitions");
        check_unique_ids(self.transitions.iter().map(|t| &t.id), self.scope, at, out);
        check_transitions(self.transitions, &modes, &timers, self.references, at, out);
    }
}

impl Validate for frbc::StorageStatus {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        let level = self.present_fill_level;
        check_finite(level, path.child("present_fill_level"), out);
        if let Some(system) = ctx.frbc
            && level.is_finite()
            && !system.storage.fill_level_range.contains(level)
        {
            let range = system.storage.fill_level_range;
            out.push(
                rules::FRBC_FILL_LEVEL_OUT_OF_RANGE,
                path.child("present_fill_level"),
                format_args!(
                    "{level} is outside the storage's range {}..{}; \
                     the Resource Manager may ignore instructions until it is back inside",
                    range.start_of_range, range.end_of_range
                ),
            );
        }
    }
}

impl Validate for frbc::ActuatorStatus {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        ModeStatus {
            actuator: self.actuator_id,
            factor: self.operation_mode_factor,
            previous_mode: self.previous_operation_mode_id,
            transition_timestamp: self.transition_timestamp,
        }
        .validate_at(path, ctx, out);
        let Some(system) = ctx.frbc else { return };
        let mode = self.active_operation_mode_id;
        match system.actuator(&self.actuator_id) {
            None => unknown(
                rules::FRBC_UNKNOWN_ACTUATOR,
                self.actuator_id,
                ACTUATOR,
                path.child("actuator_id"),
                out,
            ),
            Some(a) if a.operation_mode(&mode).is_none() => {
                unknown(
                    rules::FRBC_UNKNOWN_MODE,
                    mode,
                    MODE,
                    path.child("active_operation_mode_id"),
                    out,
                );
            }
            Some(_) => {}
        }
    }
}

const ACTUATOR: &str = "an actuator of this system";
const MODE: &str = "an operation mode of this actuator";
const SYSTEM_MODE: &str = "an operation mode of this system";
const TIMER: &str = "a timer of this actuator";

impl Validate for frbc::TimerStatus {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        let Some(system) = ctx.frbc else { return };
        match system.actuator(&self.actuator_id) {
            None => unknown(
                rules::FRBC_UNKNOWN_ACTUATOR,
                self.actuator_id,
                ACTUATOR,
                path.child("actuator_id"),
                out,
            ),
            Some(a) if a.timer(&self.timer_id).is_none() => {
                unknown(
                    rules::UNKNOWN_TIMER,
                    self.timer_id,
                    TIMER,
                    path.child("timer_id"),
                    out,
                );
            }
            Some(_) => {}
        }
    }
}

/// `S2J schemas/FRBC.StorageDescription`: the three `provides_*` flags.
fn check_offered(
    ctx: &Context<'_>,
    offered: impl Fn(&frbc::StorageDescription) -> bool,
    flag: &str,
    path: Path<'_>,
    out: &mut Report,
) {
    if ctx.frbc.is_some_and(|system| !offered(&system.storage)) {
        out.push(
            rules::FRBC_NOT_OFFERED,
            path,
            format_args!("the storage description said {flag} is false"),
        );
    }
}

impl Validate for frbc::LeakageBehaviour {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        bounded!(
            self.elements,
            "FRBC.LeakageBehaviour",
            "elements",
            path,
            out
        );
        check_scheduled(self.valid_from, path.child("valid_from"), ctx, out);
        let elements = path.child("elements");
        for (i, element) in self.elements.iter().enumerate() {
            let at = elements.index(i);
            check_band(element.fill_level_range, at.child("fill_level_range"), out);
            check_finite(element.leakage_rate, at.child("leakage_rate"), out);
        }
        check_contiguous(
            self.elements.iter().map(|e| e.fill_level_range),
            rules::FRBC_LEAKAGE_CONTIGUOUS,
            elements,
            out,
        );
        check_offered(
            ctx,
            |s| s.provides_leakage_behaviour,
            "provides_leakage_behaviour",
            path,
            out,
        );
    }
}

impl Validate for frbc::UsageForecast {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        bounded!(self.elements, "FRBC.UsageForecast", "elements", path, out);
        check_scheduled(self.start_time, path.child("start_time"), ctx, out);
        for (i, element) in self.elements.iter().enumerate() {
            check_percentiles(
                &element.bands_ascending(),
                path.child("elements").index(i),
                out,
            );
        }
        check_offered(
            ctx,
            |s| s.provides_usage_forecast,
            "provides_usage_forecast",
            path,
            out,
        );
    }
}

impl Validate for frbc::FillLevelTargetProfile {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        bounded!(
            self.elements,
            "FRBC.FillLevelTargetProfile",
            "elements",
            path,
            out
        );
        check_scheduled(self.start_time, path.child("start_time"), ctx, out);
        for (i, element) in self.elements.iter().enumerate() {
            // May be a single point, unlike an operation mode's band: "The start of the
            // range must be smaller or equal to the end of the range".
            check_range(
                element.fill_level_range,
                path.child("elements").index(i).child("fill_level_range"),
                out,
            );
        }
        check_offered(
            ctx,
            |s| s.provides_fill_level_target_profile,
            "provides_fill_level_target_profile",
            path,
            out,
        );
    }
}

/// An instruction for a resource that has described nothing names nothing. One whose
/// description is published and not in force yet is let through: the clocks may differ.
fn check_described(
    kind: RevokableObjects,
    rule: super::RuleId,
    id: Id,
    path: Path<'_>,
    ctx: &Context<'_>,
    out: &mut Report,
) {
    if ctx
        .published
        .is_some_and(|published| published.iter().all(|(k, _)| *k != kind))
    {
        out.push_related(
            rule,
            path,
            format_args!("{id} names nothing: no system description is published"),
            [id],
        );
    }
}

impl Validate for frbc::Instruction {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        check_factor(
            self.operation_mode_factor,
            path.child("operation_mode_factor"),
            out,
        );
        check_instruction(self.id, self.execution_time, path, ctx, out);

        let Some(system) = ctx.frbc else {
            check_described(
                RevokableObjects::FrbcSystemDescription,
                rules::FRBC_UNKNOWN_ACTUATOR,
                self.actuator_id,
                path.child("actuator_id"),
                ctx,
                out,
            );
            return;
        };
        let Some(actuator) = system.actuator(&self.actuator_id) else {
            unknown(
                rules::FRBC_UNKNOWN_ACTUATOR,
                self.actuator_id,
                ACTUATOR,
                path.child("actuator_id"),
                out,
            );
            return;
        };
        let Some(mode) = actuator.operation_mode(&self.operation_mode) else {
            unknown(
                rules::FRBC_UNKNOWN_MODE,
                self.operation_mode,
                MODE,
                path.child("operation_mode"),
                out,
            );
            return;
        };
        check_mode_change(
            &ModeCheck {
                actuator: self.actuator_id,
                mode: mode.id,
                execution_time: self.execution_time,
                abnormal_condition: self.abnormal_condition,
                abnormal_only: mode.abnormal_condition_only,
                transitions: &actuator.transitions,
                timers: &actuator.timers,
            },
            path,
            ctx,
            out,
        );
    }
}

// ---------------------------------------------------------------------------
// OMBC
// ---------------------------------------------------------------------------

impl Validate for ombc::SystemDescription {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        bounded!(
            self.operation_modes,
            "OMBC.SystemDescription",
            "operation_modes",
            path,
            out
        );
        bounded!(
            self.transitions,
            "OMBC.SystemDescription",
            "transitions",
            path,
            out
        );
        bounded!(self.timers, "OMBC.SystemDescription", "timers", path, out);
        check_scheduled(self.valid_from, path.child("valid_from"), ctx, out);
        let machine = Machine {
            timers: &self.timers,
            transitions: &self.transitions,
            scope: "this description",
            references: rules::OMBC_TRANSITION_REFERENCES,
        };
        machine.check(self.operation_modes.iter().map(|m| &m.id), path, out);

        for (i, mode) in self.operation_modes.iter().enumerate() {
            let modes = path.child("operation_modes");
            let at = modes.index(i);
            bounded!(
                mode.power_ranges,
                "OMBC.OperationMode",
                "power_ranges",
                at,
                out
            );
            check_power_ranges(&mode.power_ranges, at, out);
            if let Some(costs) = mode.running_costs {
                check_unordered(costs, at.child("running_costs"), out);
            }
        }
        let costs = any_transition_costs(&self.transitions)
            || self
                .operation_modes
                .iter()
                .any(|m| m.running_costs.is_some());
        check_currency(costs, path, ctx, out);
    }
}

impl Validate for ombc::Status {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        ModeStatus {
            actuator: Id::NIL,
            factor: self.operation_mode_factor,
            previous_mode: self.previous_operation_mode_id,
            transition_timestamp: self.transition_timestamp,
        }
        .validate_at(path, ctx, out);
        let mode = self.active_operation_mode_id;
        if ctx.ombc.is_some_and(|s| s.operation_mode(&mode).is_none()) {
            unknown(
                rules::OMBC_UNKNOWN_MODE,
                mode,
                SYSTEM_MODE,
                path.child("active_operation_mode_id"),
                out,
            );
        }
    }
}

impl Validate for ombc::TimerStatus {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        if ctx.ombc.is_some_and(|s| s.timer(&self.timer_id).is_none()) {
            unknown(
                rules::UNKNOWN_TIMER,
                self.timer_id,
                "a timer of this system",
                path.child("timer_id"),
                out,
            );
        }
    }
}

impl Validate for ombc::Instruction {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        check_factor(
            self.operation_mode_factor,
            path.child("operation_mode_factor"),
            out,
        );
        check_instruction(self.id, self.execution_time, path, ctx, out);

        let Some(system) = ctx.ombc else {
            check_described(
                RevokableObjects::OmbcSystemDescription,
                rules::OMBC_UNKNOWN_MODE,
                self.operation_mode_id,
                path.child("operation_mode_id"),
                ctx,
                out,
            );
            return;
        };
        let Some(mode) = system.operation_mode(&self.operation_mode_id) else {
            unknown(
                rules::OMBC_UNKNOWN_MODE,
                self.operation_mode_id,
                SYSTEM_MODE,
                path.child("operation_mode_id"),
                out,
            );
            return;
        };
        check_mode_change(
            &ModeCheck {
                actuator: Id::NIL,
                mode: mode.id,
                execution_time: self.execution_time,
                abnormal_condition: self.abnormal_condition,
                abnormal_only: mode.abnormal_condition_only,
                transitions: &system.transitions,
                timers: &system.timers,
            },
            path,
            ctx,
            out,
        );
    }
}

// ---------------------------------------------------------------------------
// DDBC
// ---------------------------------------------------------------------------

impl Validate for ddbc::SystemDescription {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        bounded!(
            self.actuators,
            "DDBC.SystemDescription",
            "actuators",
            path,
            out
        );
        check_scheduled(self.valid_from, path.child("valid_from"), ctx, out);
        let actuators = path.child("actuators");
        check_unique_ids(
            self.actuators.iter().map(|a| &a.id),
            "the Resource Manager",
            actuators,
            out,
        );
        for (i, actuator) in self.actuators.iter().enumerate() {
            actuator.validate_at(actuators.index(i), ctx, out);
        }

        let at = path.child("present_demand_rate");
        if let Some(rate) = self.present_demand_rate {
            check_unordered(rate, at, out);
        }
        // The codec enforces this on the way in; here it is an endpoint's own mistake,
        // found before a peer refuses it (E13).
        let carries = ctx.profile.ddbc_system_description_carries_demand_rate();
        match (carries, self.present_demand_rate.is_some()) {
            (true, false) => out.push(
                rules::PROFILE_FIELD,
                at,
                format_args!("present_demand_rate is required in S2 JSON {}", ctx.profile),
            ),
            (false, true) => out.push(
                rules::PROFILE_FIELD,
                at,
                format_args!(
                    "present_demand_rate was removed in S2 JSON {}; \
                     send DDBC.PresentDemandStatus instead",
                    ctx.profile
                ),
            ),
            _ => {}
        }

        let costs = self.actuators.iter().any(|a| {
            any_transition_costs(&a.transitions)
                || a.operation_modes.iter().any(|m| m.running_costs.is_some())
        });
        check_currency(costs, path, ctx, out);
    }
}

impl Validate for ddbc::ActuatorDescription {
    fn validate_at(&self, path: Path<'_>, _ctx: &Context<'_>, out: &mut Report) {
        bounded!(
            self.operation_modes,
            "DDBC.ActuatorDescription",
            "operation_modes",
            path,
            out
        );
        // The wire spells it without the second `i` (erratum E5).
        bounded!(
            self.supported_commodities,
            "DDBC.ActuatorDescription",
            "supported_commodites",
            path,
            out
        );
        bounded!(
            self.transitions,
            "DDBC.ActuatorDescription",
            "transitions",
            path,
            out
        );
        bounded!(self.timers, "DDBC.ActuatorDescription", "timers", path, out);
        let commodities = Commodities::check(
            &self.supported_commodities,
            path.child("supported_commodites"),
            out,
        );
        let machine = Machine {
            timers: &self.timers,
            transitions: &self.transitions,
            scope: "this actuator",
            references: rules::DDBC_TRANSITION_REFERENCES,
        };
        machine.check(self.operation_modes.iter().map(|m| &m.id), path, out);

        for (i, mode) in self.operation_modes.iter().enumerate() {
            let modes = path.child("operation_modes");
            let at = modes.index(i);
            bounded!(
                mode.power_ranges,
                "DDBC.OperationMode",
                "power_ranges",
                at,
                out
            );
            check_power_ranges(&mode.power_ranges, at, out);
            commodities.check_covered(&mode.power_ranges, at, out);
            check_unordered(mode.supply_range, at.child("supply_range"), out);
            if let Some(costs) = mode.running_costs {
                check_unordered(costs, at.child("running_costs"), out);
            }
        }
    }
}

impl Validate for ddbc::PresentDemandStatus {
    fn validate_at(&self, path: Path<'_>, _ctx: &Context<'_>, out: &mut Report) {
        check_unordered(
            self.present_demand_rate,
            path.child("present_demand_rate"),
            out,
        );
    }
}

impl Validate for ddbc::ActuatorStatus {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        ModeStatus {
            actuator: self.actuator_id,
            factor: self.operation_mode_factor,
            previous_mode: self.previous_operation_mode_id,
            transition_timestamp: self.transition_timestamp,
        }
        .validate_at(path, ctx, out);
        let Some(system) = ctx.ddbc else { return };
        let mode = self.active_operation_mode_id;
        match system.actuator(&self.actuator_id) {
            None => unknown(
                rules::DDBC_UNKNOWN_ACTUATOR,
                self.actuator_id,
                ACTUATOR,
                path.child("actuator_id"),
                out,
            ),
            Some(a) if a.operation_mode(&mode).is_none() => {
                unknown(
                    rules::DDBC_UNKNOWN_MODE,
                    mode,
                    MODE,
                    path.child("active_operation_mode_id"),
                    out,
                );
            }
            Some(_) => {}
        }
    }
}

impl Validate for ddbc::TimerStatus {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        let Some(system) = ctx.ddbc else { return };
        match system.actuator(&self.actuator_id) {
            None => unknown(
                rules::DDBC_UNKNOWN_ACTUATOR,
                self.actuator_id,
                ACTUATOR,
                path.child("actuator_id"),
                out,
            ),
            Some(a) if a.timer(&self.timer_id).is_none() => {
                unknown(
                    rules::UNKNOWN_TIMER,
                    self.timer_id,
                    TIMER,
                    path.child("timer_id"),
                    out,
                );
            }
            Some(_) => {}
        }
    }
}

impl Validate for ddbc::AverageDemandRateForecast {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        bounded!(
            self.elements,
            "DDBC.AverageDemandRateForecast",
            "elements",
            path,
            out
        );
        check_scheduled(self.start_time, path.child("start_time"), ctx, out);
        for (i, element) in self.elements.iter().enumerate() {
            check_percentiles(
                &element.bands_ascending(),
                path.child("elements").index(i),
                out,
            );
        }
        if ctx
            .ddbc
            .is_some_and(|s| !s.provides_average_demand_rate_forecast)
        {
            out.push(
                rules::DDBC_FORECAST_NOT_OFFERED,
                path,
                "the system description said provides_average_demand_rate_forecast is false",
            );
        }
    }
}

impl Validate for ddbc::Instruction {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        check_factor(
            self.operation_mode_factor,
            path.child("operation_mode_factor"),
            out,
        );
        check_instruction(self.id, self.execution_time, path, ctx, out);

        let Some(system) = ctx.ddbc else {
            check_described(
                RevokableObjects::DdbcSystemDescription,
                rules::DDBC_UNKNOWN_ACTUATOR,
                self.actuator_id,
                path.child("actuator_id"),
                ctx,
                out,
            );
            return;
        };
        let Some(actuator) = system.actuator(&self.actuator_id) else {
            unknown(
                rules::DDBC_UNKNOWN_ACTUATOR,
                self.actuator_id,
                ACTUATOR,
                path.child("actuator_id"),
                out,
            );
            return;
        };
        let Some(mode) = actuator.operation_mode(&self.operation_mode_id) else {
            unknown(
                rules::DDBC_UNKNOWN_MODE,
                self.operation_mode_id,
                MODE,
                path.child("operation_mode_id"),
                out,
            );
            return;
        };
        check_mode_change(
            &ModeCheck {
                actuator: self.actuator_id,
                mode: mode.id,
                execution_time: self.execution_time,
                abnormal_condition: self.abnormal_condition,
                abnormal_only: mode.abnormal_condition_only,
                transitions: &actuator.transitions,
                timers: &actuator.timers,
            },
            path,
            ctx,
            out,
        );
    }
}

// ---------------------------------------------------------------------------
// PEBC
// ---------------------------------------------------------------------------

impl Validate for pebc::PowerConstraints {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        bounded!(
            self.allowed_limit_ranges,
            "PEBC.PowerConstraints",
            "allowed_limit_ranges",
            path,
            out
        );
        check_scheduled(self.valid_from, path.child("valid_from"), ctx, out);
        if let Some(until) = self.valid_until {
            check_window(self.valid_from, until, path, out);
        }

        let at = path.child("allowed_limit_ranges");
        for (i, range) in self.allowed_limit_ranges.iter().enumerate() {
            check_range(
                range.range_boundary,
                at.index(i).child("range_boundary"),
                out,
            );
        }
        let has = |limit| {
            self.allowed_limit_ranges
                .iter()
                .any(|r| r.limit_type == limit)
        };
        if !has(pebc::PowerEnvelopeLimitType::UpperLimit)
            || !has(pebc::PowerEnvelopeLimitType::LowerLimit)
        {
            out.push(
                rules::PEBC_BOTH_LIMITS,
                at,
                "there must be at least one UPPER_LIMIT range and at least one LOWER_LIMIT range",
            );
        }
    }
}

fn check_window(from: Timestamp, until: Timestamp, path: Path<'_>, out: &mut Report) {
    if until < from {
        out.push(
            rules::PEBC_VALIDITY_WINDOW,
            path.child("valid_until"),
            format_args!("{until} is before valid_from {from}"),
        );
    }
}

impl Validate for pebc::EnergyConstraint {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        let (lower, upper) = (self.lower_average_power, self.upper_average_power);
        check_finite(upper, path.child("upper_average_power"), out);
        check_finite(lower, path.child("lower_average_power"), out);
        check_scheduled(self.valid_from, path.child("valid_from"), ctx, out);
        check_window(self.valid_from, self.valid_until, path, out);
        if lower > upper {
            out.push(
                rules::PEBC_ENERGY_ORDER,
                path,
                format_args!("lower_average_power {lower} is above upper_average_power {upper}"),
            );
        }
    }
}

impl Validate for pebc::Instruction {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        bounded!(
            self.power_envelopes,
            "PEBC.Instruction",
            "power_envelopes",
            path,
            out
        );
        check_instruction(self.id, self.execution_time, path, ctx, out);

        let envelopes = path.child("power_envelopes");
        check_unique_ids(
            self.power_envelopes.iter().map(|e| &e.id),
            "the Resource Manager",
            envelopes,
            out,
        );
        let constraints = ctx
            .pebc_constraints
            .and_then(|all| all.iter().find(|c| c.id == self.power_constraints_id));
        let mut seen = Quantities::default();
        for (i, envelope) in self.power_envelopes.iter().enumerate() {
            let at = envelopes.index(i);
            let quantity = envelope.commodity_quantity;
            if !seen.insert(quantity) {
                out.push(
                    rules::PEBC_ONE_ENVELOPE_PER_QUANTITY,
                    at.child("commodity_quantity"),
                    format_args!("{quantity:?} already has an envelope in this instruction"),
                );
            }
            bounded!(
                envelope.power_envelope_elements,
                "PEBC.PowerEnvelope",
                "power_envelope_elements",
                at,
                out
            );
            let elements = at.child("power_envelope_elements");
            for (j, element) in envelope.power_envelope_elements.iter().enumerate() {
                let at = elements.index(j);
                let (lower, upper) = (element.lower_limit, element.upper_limit);
                check_finite(lower, at.child("lower_limit"), out);
                check_finite(upper, at.child("upper_limit"), out);
                if lower > upper {
                    out.push(
                        rules::PEBC_ENVELOPE_LIMIT_ORDER,
                        at,
                        format_args!("lower_limit {lower} is above upper_limit {upper}"),
                    );
                }
                if let Some(constraints) = constraints {
                    let allowed = |limit| {
                        constraints
                            .ranges_for(quantity, limit)
                            .map(|r| (r.range_boundary, r.abnormal_condition_only))
                    };
                    let abnormal = self.abnormal_condition;
                    check_allowed(
                        upper,
                        allowed(pebc::PowerEnvelopeLimitType::UpperLimit),
                        abnormal,
                        at.child("upper_limit"),
                        out,
                    );
                    check_allowed(
                        lower,
                        allowed(pebc::PowerEnvelopeLimitType::LowerLimit),
                        abnormal,
                        at.child("lower_limit"),
                        out,
                    );
                }
            }
        }

        let id = self.power_constraints_id;
        let at = path.child("power_constraints_id");
        match constraints {
            None if ctx.pebc_constraints.is_some() => out.push_related(
                rules::PEBC_UNKNOWN_CONSTRAINTS,
                at,
                format_args!("{id} names no PEBC.PowerConstraints published on this session"),
                [id],
            ),
            Some(constraints) => {
                if let Some(start) = ctx.effective(self.execution_time)
                    && !constraints.is_valid_at(start)
                {
                    out.push_related(
                        rules::PEBC_NOT_IN_FORCE,
                        at,
                        format_args!("{id} is not in force at {start}, when this executes"),
                        [id],
                    );
                }
            }
            None => {}
        }
    }
}

/// One envelope limit against the ranges its constraints allow for the quantity: each with
/// whether it is for abnormal conditions only.
fn check_allowed(
    limit: f64,
    ranges: impl Iterator<Item = (NumberRange, bool)>,
    abnormal_condition: bool,
    path: Path<'_>,
    out: &mut Report,
) {
    if !limit.is_finite() {
        return;
    }
    let mut needs_abnormal = false;
    for (range, abnormal_only) in ranges {
        if range.contains(limit) {
            if abnormal_condition || !abnormal_only {
                return;
            }
            needs_abnormal = true;
        }
    }
    if needs_abnormal {
        out.push(
            rules::ABNORMAL_ONLY,
            path,
            format_args!(
                "{limit} is only allowed by a range marked abnormal_condition_only, \
                 and abnormal_condition is false"
            ),
        );
    } else {
        out.push(
            rules::PEBC_OUTSIDE_ALLOWED,
            path,
            format_args!("the constraints allow no such limit as {limit} for this quantity"),
        );
    }
}

// ---------------------------------------------------------------------------
// PPBC
// ---------------------------------------------------------------------------

impl Validate for ppbc::PowerProfileDefinition {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        bounded!(
            self.power_sequence_containers,
            "PPBC.PowerProfileDefinition",
            "power_sequences_containers",
            path,
            out
        );
        check_scheduled(self.start_time, path.child("start_time"), ctx, out);
        if self.end_time < self.start_time {
            out.push(
                rules::PPBC_WINDOW,
                path.child("end_time"),
                format_args!("{} is before start_time {}", self.end_time, self.start_time),
            );
        }

        let containers = path.child("power_sequences_containers");
        check_unique_ids(
            self.power_sequence_containers.iter().map(|c| &c.id),
            "this profile",
            containers,
            out,
        );
        let window = self.end_time.saturating_duration_since(self.start_time);
        // The best case for the whole task: the shortest sequence of every container.
        // Containers run in the order they are listed, so the window has to hold them all.
        let mut total = Duration::ZERO;
        let mut container_too_long = false;
        for (i, container) in self.power_sequence_containers.iter().enumerate() {
            let at = containers.index(i);
            container.validate_at(at, ctx, out);
            let shortest = container
                .power_sequences
                .iter()
                .map(ppbc::PowerSequence::total_duration)
                .min()
                .unwrap_or(Duration::ZERO);
            if shortest > window {
                container_too_long = true;
                out.push(
                    rules::PPBC_WINDOW_TOO_SHORT,
                    at,
                    format_args!(
                        "the shortest sequence takes {shortest} but the window is only {window}"
                    ),
                );
            }
            total = total.saturating_add(shortest);
        }
        if total > window && !container_too_long {
            out.push(
                rules::PPBC_WINDOW_TOO_SHORT,
                containers,
                format_args!(
                    "the containers run in order, so the shortest way to run them all takes \
                     {total}, but the window is only {window}"
                ),
            );
        }
    }
}

impl Validate for ppbc::PowerSequenceContainer {
    fn validate_at(&self, path: Path<'_>, _ctx: &Context<'_>, out: &mut Report) {
        bounded!(
            self.power_sequences,
            "PPBC.PowerSequenceContainer",
            "power_sequences",
            path,
            out
        );
        let sequences = path.child("power_sequences");
        check_unique_ids(
            self.power_sequences.iter().map(|s| &s.id),
            "this container",
            sequences,
            out,
        );
        for (i, sequence) in self.power_sequences.iter().enumerate() {
            let at = sequences.index(i);
            bounded!(sequence.elements, "PPBC.PowerSequence", "elements", at, out);
            let elements = at.child("elements");
            for (k, element) in sequence.elements.iter().enumerate() {
                let at = elements.index(k);
                bounded!(
                    element.power_values,
                    "PPBC.PowerSequenceElement",
                    "power_values",
                    at,
                    out
                );
                check_forecast_values(&element.power_values, at, out);
            }
        }
    }
}

impl Validate for ppbc::PowerProfileStatus {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        bounded!(
            self.sequence_container_status,
            "PPBC.PowerProfileStatus",
            "sequence_container_status",
            path,
            out
        );
        let at = path.child("sequence_container_status");
        for (i, container) in self.sequence_container_status.iter().enumerate() {
            let path = at.index(i);
            let status = container.status;
            match (status.has_started(), container.progress) {
                (true, None) => out.push(
                    rules::PPBC_PROGRESS,
                    path,
                    format_args!(
                        "{status:?} means the selected sequence has started, so progress must be present"
                    ),
                ),
                (false, Some(_)) => out.push(
                    rules::PPBC_PROGRESS_UNEXPECTED,
                    path.child("progress"),
                    format_args!("{status:?} means nothing has started yet, so progress says nothing"),
                ),
                _ => {}
            }
            if status.has_selection() && container.selected_sequence_id.is_none() {
                out.push(
                    rules::PPBC_SEQUENCE_NOT_NAMED,
                    path,
                    format_args!(
                        "{status:?} means a sequence was chosen, so selected_sequence_id must be present"
                    ),
                );
            }
        }
        if let Some(profiles) = ctx.ppbc_profiles {
            check_profile_references(&self.sequence_container_status, profiles, at, out);
        }
    }
}

/// Every status is about a container its profile has, and every container has a status.
fn check_profile_references(
    statuses: &[ppbc::PowerSequenceContainerStatus],
    profiles: &[ppbc::PowerProfileDefinition],
    path: Path<'_>,
    out: &mut Report,
) {
    let mut sorted: Vec<(usize, &ppbc::PowerSequenceContainerStatus)> =
        statuses.iter().enumerate().collect();
    sorted.sort_unstable_by_key(|(i, s)| (s.power_profile_id, s.sequence_container_id, *i));

    for group in sorted.chunk_by(|(_, a), (_, b)| a.power_profile_id == b.power_profile_id) {
        let Some((first, status)) = group.first() else {
            continue;
        };
        let profile_id = status.power_profile_id;
        let Some(profile) = profiles.iter().find(|p| p.id == profile_id) else {
            out.push_related(
                rules::PPBC_STATUS_UNKNOWN_PROFILE,
                path.index(*first).child("power_profile_id"),
                format_args!("{profile_id} names no profile published on this session"),
                [profile_id],
            );
            continue;
        };

        let mut containers: Vec<_> = profile.power_sequence_containers.iter().collect();
        containers.sort_unstable_by_key(|c| c.id);
        for (i, status) in group {
            let found = containers
                .binary_search_by(|c| c.id.cmp(&status.sequence_container_id))
                .ok()
                .and_then(|at| containers.get(at));
            let at = path.index(*i);
            match (found, status.selected_sequence_id) {
                (None, _) => unknown(
                    rules::PPBC_STATUS_UNKNOWN_OBJECT,
                    status.sequence_container_id,
                    "a container of its profile",
                    at.child("sequence_container_id"),
                    out,
                ),
                (Some(container), Some(sequence)) if container.sequence(&sequence).is_none() => {
                    unknown(
                        rules::PPBC_STATUS_UNKNOWN_OBJECT,
                        sequence,
                        "a sequence of its container",
                        at.child("selected_sequence_id"),
                        out,
                    );
                }
                _ => {}
            }
        }
        for container in containers {
            if group
                .binary_search_by(|(_, s)| s.sequence_container_id.cmp(&container.id))
                .is_err()
            {
                out.push_related(
                    rules::PPBC_STATUS_COVERAGE,
                    path,
                    format_args!(
                        "container {} of profile {profile_id} has no status",
                        container.id
                    ),
                    [container.id],
                );
            }
        }
    }
}

/// The sequence the three PPBC instructions each name.
fn check_sequence<'a>(
    profile_id: Id,
    container_id: Id,
    sequence_id: Id,
    path: Path<'_>,
    ctx: &Context<'a>,
    out: &mut Report,
) -> Option<&'a ppbc::PowerSequence> {
    let Some(profile) = ctx.ppbc_profiles?.iter().find(|p| p.id == profile_id) else {
        out.push_related(
            rules::PPBC_UNKNOWN_SEQUENCE,
            path.child("power_profile_id"),
            format_args!("{profile_id} names no profile published on this session"),
            [profile_id],
        );
        return None;
    };
    let Some((_, sequence)) = profile.resolve(&container_id, &sequence_id) else {
        out.push_related(
            rules::PPBC_UNKNOWN_SEQUENCE,
            path,
            format_args!(
                "profile {profile_id} has no sequence {sequence_id} in container {container_id}"
            ),
            [container_id, sequence_id],
        );
        return None;
    };
    Some(sequence)
}

fn check_interruptible(sequence: Option<&ppbc::PowerSequence>, path: Path<'_>, out: &mut Report) {
    if let Some(sequence) = sequence
        && !sequence.is_interruptible
    {
        out.push_related(
            rules::PPBC_NOT_INTERRUPTIBLE,
            path,
            format_args!("sequence {} says is_interruptible is false", sequence.id),
            [sequence.id],
        );
    }
}

impl Validate for ppbc::ScheduleInstruction {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        check_instruction(self.id, self.execution_time, path, ctx, out);
        let (profile, container) = (self.power_profile_id, self.sequence_container_id);
        let sequence = check_sequence(profile, container, self.power_sequence_id, path, ctx, out);
        if sequence.is_some_and(|s| s.abnormal_condition_only) && !self.abnormal_condition {
            abnormal_only(self.power_sequence_id, path, out);
        }
    }
}

impl Validate for ppbc::StartInterruptionInstruction {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        check_instruction(self.id, self.execution_time, path, ctx, out);
        let (profile, container) = (self.power_profile_id, self.sequence_container_id);
        let sequence = check_sequence(profile, container, self.power_sequence_id, path, ctx, out);
        check_interruptible(sequence, path, out);
    }
}

impl Validate for ppbc::EndInterruptionInstruction {
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
        check_instruction(self.id, self.execution_time, path, ctx, out);
        let (profile, container) = (self.power_profile_id, self.sequence_container_id);
        let sequence = check_sequence(profile, container, self.power_sequence_id, path, ctx, out);
        check_interruptible(sequence, path, out);
    }
}
