//! Every rule in the catalogue has a case that fires it.
//!
//! It enumerates [`rules::RULES`] and requires a triggering case for each, so a rule
//! cannot be published in the catalogue without one.
//!
//! It also checks the converse: that each case fires the rule it claims to, and that no
//! case fires an *error* the standard does not actually require.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::float_cmp
)]

use std::collections::BTreeSet;

use s2_kit::prelude::*;
use s2_kit::session::{CemConfig, RmConfig};
use s2_kit::testing::{Conversation, battery_system, charge};
use s2_kit::validate::{Context, Phase, Report, RuleId, TimerState, Validate, rules};

fn id(s: &str) -> Id {
    Id::parse(s).expect("a valid identifier")
}

fn at(s: &str) -> Timestamp {
    s.parse().expect("a valid timestamp")
}

fn now() -> Timestamp {
    at("2024-01-01T12:00:00Z")
}

fn q() -> CommodityQuantity {
    CommodityQuantity::ElectricPowerL1
}

/// Validate one message with no session context at all.
fn alone(message: impl Into<Message>) -> Report {
    message.into().validate(&Context::empty())
}

/// Validate one message against a context a session would have supplied.
fn with(message: impl Into<Message>, ctx: &Context<'_>) -> Report {
    message.into().validate(ctx)
}

// --- building blocks --------------------------------------------------------

fn details() -> ResourceManagerDetails {
    ResourceManagerDetails::builder()
        .resource_id(id("r1"))
        .roles(vec![Role::new(
            RoleType::EnergyStorage,
            Commodity::Electricity,
        )])
        .instruction_processing_delay(Duration::from_millis(500))
        .available_control_types(vec![ControlType::FillRateBasedControl])
        .provides_forecast(false)
        .provides_power_measurement_types(vec![q()])
        .build()
}

fn frbc_mode(id_str: &str, bands: Vec<(f64, f64)>) -> frbc::OperationMode {
    frbc::OperationMode {
        id: id(id_str),
        diagnostic_label: None,
        elements: bands
            .into_iter()
            .map(|(a, b)| frbc::OperationModeElement {
                fill_level_range: NumberRange::new(a, b),
                fill_rate: NumberRange::exactly(0.0),
                power_ranges: vec![PowerRange::exactly(0.0, q())],
                running_costs: None,
            })
            .collect(),
        abnormal_condition_only: false,
    }
}

fn frbc_system(
    modes: Vec<frbc::OperationMode>,
    transitions: Vec<Transition>,
) -> frbc::SystemDescription {
    frbc::SystemDescription {
        message_id: id("m1"),
        valid_from: now(),
        actuators: vec![frbc::ActuatorDescription {
            id: id("a1"),
            diagnostic_label: None,
            supported_commodities: vec![Commodity::Electricity],
            operation_modes: modes,
            transitions,
            timers: vec![Timer {
                id: id("timer0"),
                diagnostic_label: Some("cooldown".into()),
                duration: Duration::from_secs(600),
            }],
        }],
        storage: frbc::StorageDescription {
            diagnostic_label: None,
            fill_level_label: None,
            provides_leakage_behaviour: false,
            provides_fill_level_target_profile: false,
            provides_usage_forecast: false,
            fill_level_range: NumberRange::new(0.0, 100.0),
        },
    }
}

fn frbc_instruction(mode: &str, factor: f64) -> frbc::Instruction {
    frbc::Instruction {
        message_id: id("m2"),
        id: id("i1"),
        actuator_id: id("a1"),
        operation_mode: id(mode),
        operation_mode_factor: factor,
        execution_time: now(),
        abnormal_condition: false,
    }
}

fn pebc_constraints(abnormal_only: bool) -> pebc::PowerConstraints {
    pebc::PowerConstraints {
        message_id: id("m1"),
        id: id("pc1"),
        valid_from: now(),
        valid_until: None,
        consequence_type: pebc::PowerEnvelopeConsequenceType::Vanish,
        allowed_limit_ranges: vec![
            pebc::AllowedLimitRange {
                commodity_quantity: q(),
                limit_type: pebc::PowerEnvelopeLimitType::LowerLimit,
                range_boundary: NumberRange::new(-4000.0, 0.0),
                abnormal_condition_only: abnormal_only,
            },
            pebc::AllowedLimitRange {
                commodity_quantity: q(),
                limit_type: pebc::PowerEnvelopeLimitType::UpperLimit,
                range_boundary: NumberRange::new(0.0, 0.0),
                abnormal_condition_only: false,
            },
        ],
    }
}

fn pebc_instruction(lower: f64) -> pebc::Instruction {
    pebc::Instruction {
        message_id: id("m2"),
        id: id("i1"),
        execution_time: now(),
        abnormal_condition: false,
        power_constraints_id: id("pc1"),
        power_envelopes: vec![pebc::PowerEnvelope {
            id: id("pe1"),
            commodity_quantity: q(),
            power_envelope_elements: vec![pebc::PowerEnvelopeElement::new(
                Duration::from_secs(60),
                lower,
                0.0,
            )],
        }],
    }
}

fn ppbc_profile(interruptible: bool) -> ppbc::PowerProfileDefinition {
    ppbc::PowerProfileDefinition {
        message_id: id("m1"),
        id: id("p1"),
        start_time: now(),
        end_time: at("2024-01-01T20:00:00Z"),
        power_sequence_containers: vec![ppbc::PowerSequenceContainer {
            id: id("c1"),
            power_sequences: vec![ppbc::PowerSequence {
                id: id("s1"),
                elements: vec![ppbc::PowerSequenceElement {
                    duration: Duration::from_secs(600),
                    power_values: vec![PowerForecastValue::expected(2000.0, q())],
                }],
                is_interruptible: interruptible,
                max_pause_before: None,
                abnormal_condition_only: false,
            }],
        }],
    }
}

fn ombc_system(
    modes: Vec<ombc::OperationMode>,
    transitions: Vec<Transition>,
) -> ombc::SystemDescription {
    ombc::SystemDescription {
        message_id: id("m1"),
        valid_from: now(),
        operation_modes: modes,
        transitions,
        timers: vec![],
    }
}

fn ombc_mode(id_str: &str) -> ombc::OperationMode {
    ombc::OperationMode {
        id: id(id_str),
        diagnostic_label: None,
        power_ranges: vec![PowerRange::exactly(0.0, q())],
        running_costs: None,
        abnormal_condition_only: false,
    }
}

fn ddbc_system(costs: Option<NumberRange>) -> ddbc::SystemDescription {
    ddbc::SystemDescription {
        message_id: id("m1"),
        valid_from: now(),
        actuators: vec![ddbc::ActuatorDescription {
            id: id("a1"),
            diagnostic_label: None,
            supported_commodities: vec![Commodity::Electricity],
            operation_modes: vec![ddbc::OperationMode {
                id: id("om1"),
                diagnostic_label: None,
                power_ranges: vec![PowerRange::exactly(0.0, q())],
                supply_range: NumberRange::new(0.0, 1.0),
                running_costs: costs,
                abnormal_condition_only: false,
            }],
            transitions: vec![],
            timers: vec![],
        }],
        present_demand_rate: None,
        provides_average_demand_rate_forecast: false,
    }
}

fn ddbc_instruction(actuator: &str, mode: &str) -> ddbc::Instruction {
    ddbc::Instruction {
        message_id: id("m2"),
        id: id("i1"),
        execution_time: now(),
        abnormal_condition: false,
        actuator_id: id(actuator),
        operation_mode_id: id(mode),
        operation_mode_factor: 0.5,
    }
}

fn not_scheduled(profile: &str, container: &str) -> ppbc::PowerProfileStatus {
    ppbc::PowerProfileStatus {
        message_id: id("m1"),
        sequence_container_status: vec![ppbc::PowerSequenceContainerStatus {
            power_profile_id: id(profile),
            sequence_container_id: id(container),
            selected_sequence_id: None,
            progress: None,
            status: ppbc::PowerSequenceStatus::NotScheduled,
        }],
    }
}

// --- the cases --------------------------------------------------------------

/// One case per rule: the rule it should fire, and the report from a message built to
/// break exactly that rule.
fn cases() -> Vec<(RuleId, Report)> {
    let system = frbc_system(
        vec![frbc_mode("om1", vec![(0.0, 100.0)])],
        vec![Transition::simple(id("t1"), id("om1"), id("om1"))],
    );
    let ombc = ombc_system(vec![ombc_mode("om1")], vec![]);
    let ddbc = ddbc_system(None);
    let constraints = [pebc_constraints(false)];
    let abnormal_constraints = [pebc_constraints(true)];
    let profiles = [ppbc_profile(false)];
    let interruptible = [ppbc_profile(true)];
    let interruptible_ctx = Context {
        ppbc_profiles: Some(&interruptible),
        ..Context::empty()
    };

    let details = details();

    let frbc_ctx = Context {
        frbc: Some(&system),
        ..Context::empty()
    };
    let ombc_ctx = Context {
        ombc: Some(&ombc),
        ..Context::empty()
    };
    let ddbc_ctx = Context {
        ddbc: Some(&ddbc),
        ..Context::empty()
    };

    vec![
        // --- identifiers and numbers -------------------------------------
        (
            rules::DUPLICATE_ID,
            alone(frbc_system(
                vec![
                    frbc_mode("om1", vec![(0.0, 100.0)]),
                    frbc_mode("om1", vec![(0.0, 100.0)]),
                ],
                vec![],
            )),
        ),
        (
            rules::NON_FINITE,
            alone(frbc::StorageStatus {
                message_id: id("m1"),
                present_fill_level: f64::INFINITY,
            }),
        ),
        (
            rules::RANGE_ORDER,
            alone(pebc::PowerConstraints {
                allowed_limit_ranges: vec![
                    pebc::AllowedLimitRange {
                        commodity_quantity: q(),
                        limit_type: pebc::PowerEnvelopeLimitType::LowerLimit,
                        range_boundary: NumberRange::new(0.0, -4000.0),
                        abnormal_condition_only: false,
                    },
                    pebc::AllowedLimitRange {
                        commodity_quantity: q(),
                        limit_type: pebc::PowerEnvelopeLimitType::UpperLimit,
                        range_boundary: NumberRange::new(0.0, 0.0),
                        abnormal_condition_only: false,
                    },
                ],
                ..pebc_constraints(false)
            }),
        ),
        (
            rules::RANGE_STRICT_ORDER,
            alone(frbc_system(
                vec![frbc_mode("om1", vec![(50.0, 50.0)])],
                vec![],
            )),
        ),
        (rules::FACTOR_RANGE, alone(frbc_instruction("om1", 1.3))),
        // --- message shape ------------------------------------------------
        (
            rules::ARRAY_BOUNDS,
            alone(PowerMeasurement {
                message_id: id("m1"),
                measurement_timestamp: now(),
                values: vec![],
            }),
        ),
        (
            rules::TIMESTAMP_SKEW,
            with(
                PowerMeasurement {
                    message_id: id("m1"),
                    measurement_timestamp: at("2030-01-01T12:00:00Z"),
                    values: vec![PowerValue::new(q(), 0.0)],
                },
                &Context {
                    now: Some(now()),
                    ..Context::empty()
                },
            ),
        ),
        // --- measurements and forecasts ------------------------------------
        (
            rules::ONE_VALUE_PER_QUANTITY,
            alone(PowerMeasurement {
                message_id: id("m1"),
                measurement_timestamp: now(),
                values: vec![PowerValue::new(q(), 1.0), PowerValue::new(q(), 2.0)],
            }),
        ),
        (
            rules::PHASE_EXCLUSIVITY,
            alone(PowerMeasurement {
                message_id: id("m1"),
                measurement_timestamp: now(),
                values: vec![
                    PowerValue::new(q(), 1.0),
                    PowerValue::new(CommodityQuantity::ElectricPower3PhaseSymmetric, 2.0),
                ],
            }),
        ),
        (
            rules::PERCENTILE_ORDER,
            alone(PowerForecast {
                message_id: id("m1"),
                start_time: now(),
                elements: vec![PowerForecastElement {
                    duration: Duration::from_secs(60),
                    power_values: vec![PowerForecastValue {
                        value_upper_68ppr: Some(-100.0),
                        ..PowerForecastValue::expected(0.0, q())
                    }],
                }],
            }),
        ),
        (
            rules::MEASUREMENT_NOT_OFFERED,
            with(
                PowerMeasurement {
                    message_id: id("m1"),
                    measurement_timestamp: now(),
                    values: vec![PowerValue::new(CommodityQuantity::HeatThermalPower, 1.0)],
                },
                &Context {
                    details: Some(&details),
                    ..Context::empty()
                },
            ),
        ),
        (
            rules::FORECAST_NOT_OFFERED,
            with(
                PowerForecast {
                    message_id: id("m1"),
                    start_time: now(),
                    elements: vec![PowerForecastElement {
                        duration: Duration::from_secs(60),
                        power_values: vec![PowerForecastValue::expected(0.0, q())],
                    }],
                },
                &Context {
                    details: Some(&details),
                    ..Context::empty()
                },
            ),
        ),
        // --- resource manager details --------------------------------------
        (
            rules::CONTROL_TYPE_NOT_OFFERED,
            with(
                SelectControlType {
                    message_id: id("m1"),
                    control_type: ControlType::DemandDrivenBasedControl,
                },
                &Context {
                    details: Some(&details),
                    ..Context::empty()
                },
            ),
        ),
        (
            rules::CURRENCY_REQUIRED,
            with(
                ddbc_system(Some(NumberRange::new(0.0, 1.0))),
                &Context {
                    details: Some(&details),
                    ..Context::empty()
                },
            ),
        ),
        (
            rules::DUPLICATE_ROLE,
            alone(ResourceManagerDetails {
                // The *same pair* twice. Storage-plus-consumer on one commodity is not
                // this rule's business — see `several_roles_for_one_commodity_are_fine`.
                roles: vec![
                    Role::new(RoleType::EnergyStorage, Commodity::Electricity),
                    Role::new(RoleType::EnergyStorage, Commodity::Electricity),
                ],
                ..details.clone()
            }),
        ),
        (
            rules::NO_SELECTION_OFFERED,
            alone(ResourceManagerDetails {
                available_control_types: vec![ControlType::NoSelection],
                ..details.clone()
            }),
        ),
        // --- session state ---------------------------------------------------
        (
            rules::NOT_ALLOWED_IN_STATE,
            with(
                frbc_instruction("om1", 0.5),
                &Context {
                    sender: Some(EnergyManagementRole::Cem),
                    phase: Phase::Connected,
                    ..Context::empty()
                },
            ),
        ),
        (
            rules::NOT_ALLOWED_FOR_ROLE,
            with(
                details.clone(),
                &Context {
                    sender: Some(EnergyManagementRole::Cem),
                    ..Context::empty()
                },
            ),
        ),
        (
            rules::HANDSHAKE_UNDER_CONNECT,
            with(
                Handshake {
                    message_id: id("m1"),
                    role: EnergyManagementRole::Rm,
                    supported_protocol_versions: Some(vec![ProtocolVersion::new("1.0.0")]),
                },
                &Context {
                    s2_connect: true,
                    ..Context::empty()
                },
            ),
        ),
        // --- instructions -----------------------------------------------------
        (rules::DUPLICATE_INSTRUCTION_ID, {
            let instructions = [id("i1")];
            with(
                frbc_instruction("om1", 0.5),
                &Context {
                    instructions: Some(&instructions),
                    ..Context::empty()
                },
            )
        }),
        (rules::UNKNOWN_INSTRUCTION, {
            let instructions = [id("other")];
            with(
                InstructionStatusUpdate {
                    message_id: id("m1"),
                    instruction_id: id("i1"),
                    status_type: InstructionStatus::Accepted,
                    timestamp: now(),
                },
                &Context {
                    instructions: Some(&instructions),
                    ..Context::empty()
                },
            )
        }),
        (rules::STATUS_REGRESSION, {
            let statuses = [(id("i1"), InstructionStatus::Succeeded)];
            with(
                InstructionStatusUpdate {
                    message_id: id("m1"),
                    instruction_id: id("i1"),
                    status_type: InstructionStatus::New,
                    timestamp: now(),
                },
                &Context {
                    instruction_statuses: Some(&statuses),
                    ..Context::empty()
                },
            )
        }),
        (rules::ABNORMAL_ONLY, {
            let system = frbc_system(
                vec![frbc::OperationMode {
                    abnormal_condition_only: true,
                    ..frbc_mode("om1", vec![(0.0, 100.0)])
                }],
                vec![],
            );
            with(
                frbc_instruction("om1", 0.5),
                &Context {
                    frbc: Some(&system),
                    ..Context::empty()
                },
            )
        }),
        (rules::BLOCKED_BY_TIMER, {
            let system = frbc_system(
                vec![
                    frbc_mode("om1", vec![(0.0, 100.0)]),
                    frbc_mode("om2", vec![(0.0, 100.0)]),
                ],
                vec![Transition {
                    id: id("t1"),
                    from: id("om2"),
                    to: id("om1"),
                    start_timers: vec![],
                    blocking_timers: vec![id("timer0")],
                    transition_costs: None,
                    transition_duration: None,
                    abnormal_condition_only: false,
                }],
            );
            let active = [(id("a1"), id("om2"))];
            let timers = [TimerState {
                actuator: id("a1"),
                timer: id("timer0"),
                finished_at: at("2024-01-01T13:00:00Z"),
            }];
            with(
                frbc_instruction("om1", 0.5),
                &Context {
                    frbc: Some(&system),
                    active_modes: Some(&active),
                    timers: Some(&timers),
                    now: Some(now()),
                    ..Context::empty()
                },
            )
        }),
        (rules::NO_SUCH_TRANSITION, {
            let system = frbc_system(
                vec![
                    frbc_mode("om1", vec![(0.0, 100.0)]),
                    frbc_mode("om2", vec![(0.0, 100.0)]),
                ],
                vec![],
            );
            let active = [(id("a1"), id("om2"))];
            with(
                frbc_instruction("om1", 0.5),
                &Context {
                    frbc: Some(&system),
                    active_modes: Some(&active),
                    now: Some(now()),
                    ..Context::empty()
                },
            )
        }),
        // --- revocation --------------------------------------------------------
        (
            rules::REVOKE_ROLE_MISMATCH,
            with(
                RevokeObject {
                    message_id: id("m1"),
                    object_type: RevokableObjects::FrbcSystemDescription,
                    object_id: id("x1"),
                },
                &Context {
                    sender: Some(EnergyManagementRole::Cem),
                    phase: Phase::Activated(ControlType::FillRateBasedControl),
                    ..Context::empty()
                },
            ),
        ),
        (rules::REVOKE_UNKNOWN, {
            let published = [(RevokableObjects::FrbcInstruction, id("other"))];
            with(
                RevokeObject {
                    message_id: id("m1"),
                    object_type: RevokableObjects::FrbcInstruction,
                    object_id: id("x1"),
                },
                &Context {
                    published: Some(&published),
                    ..Context::empty()
                },
            )
        }),
        // --- FRBC ---------------------------------------------------------------
        (
            rules::FRBC_ELEMENTS_CONTIGUOUS,
            alone(frbc_system(
                vec![frbc_mode("om1", vec![(0.0, 40.0), (50.0, 100.0)])],
                vec![],
            )),
        ),
        (
            rules::FRBC_LEAKAGE_CONTIGUOUS,
            alone(frbc::LeakageBehaviour {
                message_id: id("m1"),
                valid_from: now(),
                elements: vec![
                    frbc::LeakageBehaviourElement {
                        fill_level_range: NumberRange::new(0.0, 40.0),
                        leakage_rate: 0.0,
                    },
                    frbc::LeakageBehaviourElement {
                        fill_level_range: NumberRange::new(50.0, 100.0),
                        leakage_rate: 0.0,
                    },
                ],
            }),
        ),
        (
            rules::FRBC_UNKNOWN_ACTUATOR,
            with(
                frbc::Instruction {
                    actuator_id: id("nope"),
                    ..frbc_instruction("om1", 0.5)
                },
                &frbc_ctx,
            ),
        ),
        (
            rules::FRBC_UNKNOWN_MODE,
            with(frbc_instruction("nope", 0.5), &frbc_ctx),
        ),
        (
            rules::FRBC_TRANSITION_REFERENCES,
            alone(frbc_system(
                vec![frbc_mode("om1", vec![(0.0, 100.0)])],
                vec![Transition::simple(id("t1"), id("om1"), id("ghost"))],
            )),
        ),
        (
            rules::FRBC_NOT_OFFERED,
            with(
                frbc::UsageForecast {
                    message_id: id("m1"),
                    start_time: now(),
                    elements: vec![
                        frbc::UsageForecastElement::builder()
                            .duration(Duration::from_secs(60))
                            .usage_rate_expected(0.0)
                            .build(),
                    ],
                },
                &frbc_ctx,
            ),
        ),
        (
            rules::FRBC_FILL_LEVEL_OUT_OF_RANGE,
            with(
                frbc::StorageStatus {
                    message_id: id("m1"),
                    present_fill_level: 150.0,
                },
                &frbc_ctx,
            ),
        ),
        (
            rules::PEBC_NOT_IN_FORCE,
            with(
                pebc::Instruction {
                    execution_time: at("2024-01-01T11:00:00Z"),
                    ..pebc_instruction(-1000.0)
                },
                &Context {
                    pebc_constraints: Some(&constraints),
                    now: Some(at("2024-01-01T11:00:00Z")),
                    ..Context::empty()
                },
            ),
        ),
        (
            rules::PPBC_STATUS_UNKNOWN_OBJECT,
            with(not_scheduled("p1", "other"), &interruptible_ctx),
        ),
        (
            rules::PPBC_STATUS_UNKNOWN_PROFILE,
            with(not_scheduled("other", "c1"), &interruptible_ctx),
        ),
        (rules::TRANSITION_TIME_MISSING, {
            let active = [(Id::NIL, id("om0"))];
            with(
                ombc::Status {
                    message_id: id("m1"),
                    active_operation_mode_id: id("om1"),
                    operation_mode_factor: 0.0,
                    previous_operation_mode_id: Some(id("om0")),
                    transition_timestamp: None,
                },
                &Context {
                    active_modes: Some(&active),
                    ..Context::empty()
                },
            )
        }),
        (rules::PREVIOUS_MODE_MISSING, {
            // `a1` has reported before — that is what `active_modes` records — so this
            // status is not its first and must name the mode it came from. A second
            // actuator's first status is still a first status, which is why the key is
            // the actuator and not a session-wide flag.
            let active = [(id("a1"), id("om0"))];
            with(
                frbc::ActuatorStatus {
                    message_id: id("m1"),
                    actuator_id: id("a1"),
                    active_operation_mode_id: id("om1"),
                    operation_mode_factor: 0.0,
                    previous_operation_mode_id: None,
                    transition_timestamp: None,
                },
                &Context {
                    active_modes: Some(&active),
                    ..Context::empty()
                },
            )
        }),
        (
            rules::ROLE_REQUIRED_FIELD,
            alone(Handshake {
                message_id: id("m1"),
                role: EnergyManagementRole::Rm,
                // Mandatory for an RM, optional for a CEM — which is why the schema
                // cannot say it and a rule has to.
                supported_protocol_versions: None,
            }),
        ),
        // --- actuator descriptions -----------------------------------------------
        (rules::COMMODITY_WITHOUT_POWER_RANGE, {
            // The actuator says it burns gas as well as drawing electricity, but the
            // operation mode publishes only an electric range — so a CEM has no way to
            // work out the gas flow the mode implies, and `s2-python` would refuse the
            // whole description.
            let mut system = frbc_system(vec![frbc_mode("om1", vec![(0.0, 100.0)])], vec![]);
            system.actuators[0].supported_commodities =
                vec![Commodity::Electricity, Commodity::Gas];
            alone(system)
        }),
        (rules::DUPLICATE_SUPPORTED_COMMODITY, {
            let mut system = frbc_system(vec![frbc_mode("om1", vec![(0.0, 100.0)])], vec![]);
            system.actuators[0].supported_commodities =
                vec![Commodity::Electricity, Commodity::Electricity];
            alone(system)
        }),
        // --- PEBC ----------------------------------------------------------------
        (
            rules::PEBC_BOTH_LIMITS,
            alone(pebc::PowerConstraints {
                allowed_limit_ranges: vec![
                    pebc::AllowedLimitRange {
                        commodity_quantity: q(),
                        limit_type: pebc::PowerEnvelopeLimitType::LowerLimit,
                        range_boundary: NumberRange::new(-4000.0, 0.0),
                        abnormal_condition_only: false,
                    },
                    pebc::AllowedLimitRange {
                        commodity_quantity: q(),
                        limit_type: pebc::PowerEnvelopeLimitType::LowerLimit,
                        range_boundary: NumberRange::new(-2000.0, 0.0),
                        abnormal_condition_only: false,
                    },
                ],
                ..pebc_constraints(false)
            }),
        ),
        (
            rules::PEBC_VALIDITY_WINDOW,
            alone(pebc::PowerConstraints {
                valid_from: at("2024-01-01T13:00:00Z"),
                valid_until: Some(at("2024-01-01T12:00:00Z")),
                ..pebc_constraints(false)
            }),
        ),
        (
            rules::PEBC_ENVELOPE_LIMIT_ORDER,
            alone(pebc::Instruction {
                power_envelopes: vec![pebc::PowerEnvelope {
                    id: id("pe1"),
                    commodity_quantity: q(),
                    power_envelope_elements: vec![pebc::PowerEnvelopeElement::new(
                        Duration::from_secs(60),
                        100.0,
                        -100.0,
                    )],
                }],
                ..pebc_instruction(-1000.0)
            }),
        ),
        (
            rules::PEBC_ONE_ENVELOPE_PER_QUANTITY,
            alone(pebc::Instruction {
                power_envelopes: vec![
                    pebc::PowerEnvelope {
                        id: id("pe1"),
                        commodity_quantity: q(),
                        power_envelope_elements: vec![pebc::PowerEnvelopeElement::new(
                            Duration::from_secs(60),
                            -100.0,
                            0.0,
                        )],
                    },
                    pebc::PowerEnvelope {
                        id: id("pe2"),
                        commodity_quantity: q(),
                        power_envelope_elements: vec![pebc::PowerEnvelopeElement::new(
                            Duration::from_secs(60),
                            -100.0,
                            0.0,
                        )],
                    },
                ],
                ..pebc_instruction(-1000.0)
            }),
        ),
        (
            rules::PEBC_UNKNOWN_CONSTRAINTS,
            with(
                pebc::Instruction {
                    power_constraints_id: id("ghost"),
                    ..pebc_instruction(-1000.0)
                },
                &Context {
                    pebc_constraints: Some(&constraints),
                    ..Context::empty()
                },
            ),
        ),
        (
            rules::PEBC_OUTSIDE_ALLOWED,
            with(
                pebc_instruction(-9000.0),
                &Context {
                    pebc_constraints: Some(&constraints),
                    ..Context::empty()
                },
            ),
        ),
        (
            rules::PEBC_ENERGY_ORDER,
            alone(pebc::EnergyConstraint {
                message_id: id("m1"),
                id: id("ec1"),
                valid_from: now(),
                valid_until: at("2024-01-01T13:00:00Z"),
                upper_average_power: 1000.0,
                lower_average_power: 3000.0,
                commodity_quantity: q(),
            }),
        ),
        // --- PPBC ------------------------------------------------------------------
        (
            rules::PPBC_WINDOW,
            alone(ppbc::PowerProfileDefinition {
                start_time: at("2024-01-01T20:00:00Z"),
                end_time: at("2024-01-01T08:00:00Z"),
                ..ppbc_profile(false)
            }),
        ),
        (
            rules::PPBC_UNKNOWN_SEQUENCE,
            with(
                ppbc::ScheduleInstruction {
                    message_id: id("m1"),
                    id: id("i1"),
                    power_profile_id: id("p1"),
                    sequence_container_id: id("c1"),
                    power_sequence_id: id("ghost"),
                    execution_time: now(),
                    abnormal_condition: false,
                },
                &Context {
                    ppbc_profiles: Some(&profiles),
                    ..Context::empty()
                },
            ),
        ),
        (
            rules::PPBC_NOT_INTERRUPTIBLE,
            with(
                ppbc::StartInterruptionInstruction {
                    message_id: id("m1"),
                    id: id("i1"),
                    power_profile_id: id("p1"),
                    sequence_container_id: id("c1"),
                    power_sequence_id: id("s1"),
                    execution_time: now(),
                    abnormal_condition: false,
                },
                &Context {
                    ppbc_profiles: Some(&profiles),
                    ..Context::empty()
                },
            ),
        ),
        (
            rules::PPBC_STATUS_COVERAGE,
            with(not_scheduled("p1", "other"), &interruptible_ctx),
        ),
        (
            rules::PPBC_PROGRESS,
            alone(ppbc::PowerProfileStatus {
                message_id: id("m1"),
                sequence_container_status: vec![ppbc::PowerSequenceContainerStatus {
                    power_profile_id: id("p1"),
                    sequence_container_id: id("c1"),
                    selected_sequence_id: Some(id("s1")),
                    progress: None,
                    status: ppbc::PowerSequenceStatus::Executing,
                }],
            }),
        ),
        (
            rules::PPBC_WINDOW_TOO_SHORT,
            alone(ppbc::PowerProfileDefinition {
                end_time: at("2024-01-01T12:01:00Z"),
                ..ppbc_profile(false)
            }),
        ),
        // Progress for a sequence that has not started: a *warning*, because "must be
        // provided, unless …" permits omission rather than forbidding presence.
        (
            rules::PPBC_PROGRESS_UNEXPECTED,
            alone(ppbc::PowerProfileStatus {
                message_id: id("m1"),
                sequence_container_status: vec![ppbc::PowerSequenceContainerStatus {
                    power_profile_id: id("p1"),
                    sequence_container_id: id("c1"),
                    selected_sequence_id: Some(id("s1")),
                    progress: Some(Duration::ZERO),
                    status: ppbc::PowerSequenceStatus::Scheduled,
                }],
            }),
        ),
        // A status that claims a selection without naming it.
        (
            rules::PPBC_SEQUENCE_NOT_NAMED,
            alone(ppbc::PowerProfileStatus {
                message_id: id("m1"),
                sequence_container_status: vec![ppbc::PowerSequenceContainerStatus {
                    power_profile_id: id("p1"),
                    sequence_container_id: id("c1"),
                    selected_sequence_id: None,
                    progress: Some(Duration::from_secs(60)),
                    status: ppbc::PowerSequenceStatus::Executing,
                }],
            }),
        ),
        // --- OMBC --------------------------------------------------------------------
        (
            rules::OMBC_UNKNOWN_MODE,
            with(
                ombc::Instruction {
                    message_id: id("m2"),
                    id: id("i1"),
                    execution_time: now(),
                    operation_mode_id: id("ghost"),
                    operation_mode_factor: 0.5,
                    abnormal_condition: false,
                },
                &ombc_ctx,
            ),
        ),
        (
            rules::OMBC_TRANSITION_REFERENCES,
            alone(ombc_system(
                vec![ombc_mode("om1")],
                vec![Transition::simple(id("t1"), id("om1"), id("ghost"))],
            )),
        ),
        // --- DDBC --------------------------------------------------------------------
        (
            rules::DDBC_UNKNOWN_ACTUATOR,
            with(ddbc_instruction("ghost", "om1"), &ddbc_ctx),
        ),
        (
            rules::DDBC_UNKNOWN_MODE,
            with(ddbc_instruction("a1", "ghost"), &ddbc_ctx),
        ),
        (rules::DDBC_TRANSITION_REFERENCES, {
            let mut system = ddbc_system(None);
            system.actuators[0].transitions =
                vec![Transition::simple(id("t1"), id("om1"), id("ghost"))];
            alone(system)
        }),
        // A status about a timer nobody declared. Its own rule rather than the transition
        // rule's, because one identifier must mean one condition (D28).
        (
            rules::UNKNOWN_TIMER,
            with(
                ddbc::TimerStatus {
                    message_id: id("m2"),
                    timer_id: id("ghost"),
                    actuator_id: id("a1"),
                    finished_at: now(),
                },
                &ddbc_ctx,
            ),
        ),
        // The one field the two tagged versions of S2 JSON disagree about, checked on the
        // way *out* so an endpoint learns at its own call site (E13).
        (
            rules::PROFILE_FIELD,
            with(
                ddbc_system(None),
                &Context {
                    profile: WireProfile::V0_0_2Beta,
                    ..Context::empty()
                },
            ),
        ),
        (
            rules::DDBC_FORECAST_NOT_OFFERED,
            with(
                ddbc::AverageDemandRateForecast {
                    message_id: id("m1"),
                    start_time: now(),
                    elements: vec![
                        ddbc::AverageDemandRateForecastElement::builder()
                            .duration(Duration::from_secs(60))
                            .demand_rate_expected(0.0)
                            .build(),
                    ],
                },
                &ddbc_ctx,
            ),
        ),
        // `abnormal_condition_only` also reaches the PEBC path, where an envelope may
        // only be chosen from a range marked for abnormal conditions.
        (
            rules::ABNORMAL_ONLY,
            with(
                pebc_instruction(-1000.0),
                &Context {
                    pebc_constraints: Some(&abnormal_constraints),
                    ..Context::empty()
                },
            ),
        ),
    ]
}

/// The three rules the session engines raise, which no `Validate` implementation can.
///
/// They describe how a message *arrived*, so they are covered by driving a real session
/// rather than by validating a hand-built message.
fn engine_cases() -> Vec<(RuleId, Report)> {
    let mut out = Vec::new();

    // A frame that is not JSON at all.
    let mut rm =
        s2_kit::session::RmSession::new(RmConfig::default(), s2_kit::testing::battery_details());
    rm.open(now());
    out.push((
        rules::DECODE_FAILED,
        rm.handle_text("{ not json", now()).report,
    ));

    // A well-formed message carrying a property the schema does not define, read by a
    // proxy-style lenient session: forwarded, and the removal reported.
    //
    // The handshake has to be over first: `SelectControlType` before the two sides have
    // agreed a version is `S2-STATE-001`, which would refuse the message for the wrong
    // reason and cover nothing.
    let mut lenient = RmConfig::default();
    lenient.strictness = s2_kit::codec::Strictness::Lenient;
    let mut rm = s2_kit::session::RmSession::new(lenient, s2_kit::testing::battery_details());
    rm.open(now());
    assert!(
        rm.handle_text(
            r#"{"message_type":"HandshakeResponse","message_id":"h1",
                "selected_protocol_version":"1.0.0"}"#,
            now(),
        )
        .accepted()
    );
    while rm.poll_event().is_some() {}
    let with_extra = r#"{"message_type":"SelectControlType","message_id":"m9",
        "control_type":"NO_SELECTION","vendor_extension":1}"#;
    assert!(rm.handle_text(with_extra, now()).accepted());
    let pruned = rm
        .poll_event()
        .and_then(|e| match e {
            s2_kit::session::RmEvent::Warnings { report, .. } => Some(report),
            _ => None,
        })
        .expect("a lenient session reports what it dropped");
    out.push((rules::UNKNOWN_PROPERTY, pruned));

    // An application that cannot act right now.
    let mut rm =
        s2_kit::session::RmSession::new(RmConfig::default(), s2_kit::testing::battery_details());
    rm.open(now());
    // Past the handshake first, so what the policy refuses is a message the state table
    // would otherwise have accepted — and so the policy does not refuse the handshake.
    rm.handle_text(
        r#"{"message_type":"HandshakeResponse","message_id":"h1",
            "selected_protocol_version":"1.0.0"}"#,
        now(),
    );
    while rm.poll_event().is_some() {}
    rm.set_inbound_policy(|_| {
        Some(s2_kit::session::Refusal::Temporary(
            "the device is not reachable right now".to_string(),
        ))
    });
    let refused = rm.handle_text(
        r#"{"message_type":"SelectControlType","message_id":"m9","control_type":"NO_SELECTION"}"#,
        now(),
    );
    assert_eq!(refused.status, ReceptionStatusValues::TemporaryError);
    let report = rm
        .poll_event()
        .and_then(|e| match e {
            s2_kit::session::RmEvent::Refused { report, .. } => Some(report),
            _ => None,
        })
        .expect("a refusal is an event");
    out.push((rules::APPLICATION_REFUSED, report));

    // A property written as `null`.
    let decoded = s2_kit::codec::decode_with(
        r#"{"message_type":"SessionRequest","message_id":"m1","request":"TERMINATE",
            "diagnostic_label":null}"#,
        &s2_kit::codec::DecodeOptions::default(),
    )
    .unwrap();
    out.push((rules::EXPLICIT_NULL, decoded.warnings()));

    // The same identifier twice.
    let mut analyzer = s2_kit::session::Analyzer::new();
    let request = r#"{"message_type":"SessionRequest","message_id":"m1","request":"TERMINATE"}"#;
    analyzer.observe(EnergyManagementRole::Rm, request, now());
    let again = analyzer.observe(EnergyManagementRole::Rm, request, now());
    out.push((rules::DUPLICATE_MESSAGE_ID, again.report));

    out
}

#[test]
fn a_pruned_property_is_a_warning_and_not_an_error() {
    // A lenient proxy forwards what it dropped; it does not refuse it. A report handed
    // to a `Warnings` event that answered `has_errors()` would be a contradiction the
    // caller has no way to resolve.
    for (rule, report) in engine_cases() {
        if rule == rules::UNKNOWN_PROPERTY {
            assert!(
                !report.has_errors(),
                "a warning event must not carry errors: {report}"
            );
        }
    }
}

#[test]
fn every_case_fires_the_rule_it_claims_to() {
    for (rule, report) in cases().into_iter().chain(engine_cases()) {
        assert!(
            report.contains(rule),
            "the case for {rule} fired {:?} instead",
            report.fired().collect::<Vec<_>>()
        );
    }
}

/// A battery is a store, a load and a generator for electricity (erratum E30). `S2-RMD-003`
/// reports a repeated `(role, commodity)` pair and nothing else.
#[test]
fn several_roles_for_one_commodity_are_fine() {
    let battery = ResourceManagerDetails {
        roles: vec![
            Role::new(RoleType::EnergyStorage, Commodity::Electricity),
            Role::new(RoleType::EnergyConsumer, Commodity::Electricity),
            Role::new(RoleType::EnergyProducer, Commodity::Electricity),
        ],
        ..details()
    };
    let report = alone(battery.clone());
    assert!(
        !report.contains(rules::DUPLICATE_ROLE),
        "three roles for electricity are what the schema's cap of three allows: {report:?}"
    );
    assert!(
        report.is_empty(),
        "and nothing else fires either: {report:?}"
    );

    // The cap itself is still enforced, by S2-MSG-001.
    let mut four = battery;
    four.roles
        .push(Role::new(RoleType::EnergyConsumer, Commodity::Heat));
    assert!(
        alone(four).contains(rules::ARRAY_BOUNDS),
        "a fourth role exceeds the schema's maxItems of 3"
    );
}

/// "Unless the active FRBC.OperationMode is the first": a fact about one actuator, not about
/// the session.
#[test]
fn the_previous_mode_rule_is_per_actuator() {
    let first_status = |actuator: &str| frbc::ActuatorStatus {
        message_id: id("m1"),
        actuator_id: id(actuator),
        active_operation_mode_id: id("om1"),
        operation_mode_factor: 0.0,
        previous_operation_mode_id: None,
        transition_timestamp: None,
    };
    // `a1` has reported before; `a2` has not.
    let active = [(id("a1"), id("om0"))];
    let ctx = Context {
        active_modes: Some(&active),
        ..Context::empty()
    };

    assert!(
        first_status("a1")
            .validate(&ctx)
            .contains(rules::PREVIOUS_MODE_MISSING),
        "a1 has a history, so its status must name the mode it came from"
    );
    assert!(
        !first_status("a2")
            .validate(&ctx)
            .contains(rules::PREVIOUS_MODE_MISSING),
        "a2's first status is a first status, whatever a1 has done"
    );
}

/// The rule identifier a peer receives names the control type it is actually speaking.
///
/// All three control types carry the same `previous_operation_mode_id` field, so all three
/// answer with the same neutral identifier rather than an FRBC one.
#[test]
fn one_neutral_identifier_covers_all_three_control_types() {
    let ombc_active = [(s2_kit::types::Id::NIL, id("om0"))];
    let ombc_report = ombc::Status {
        message_id: id("m1"),
        active_operation_mode_id: id("om1"),
        operation_mode_factor: 0.0,
        previous_operation_mode_id: None,
        transition_timestamp: None,
    }
    .validate(&Context {
        active_modes: Some(&ombc_active),
        ..Context::empty()
    });

    let ddbc_active = [(id("a1"), id("om0"))];
    let ddbc_report = ddbc::ActuatorStatus {
        message_id: id("m1"),
        actuator_id: id("a1"),
        active_operation_mode_id: id("om1"),
        operation_mode_factor: 0.0,
        previous_operation_mode_id: None,
        transition_timestamp: None,
    }
    .validate(&Context {
        active_modes: Some(&ddbc_active),
        ..Context::empty()
    });

    for report in [&ombc_report, &ddbc_report] {
        assert!(report.contains(rules::PREVIOUS_MODE_MISSING));
        assert!(
            report.fired().all(|r| !r.as_str().starts_with("S2-FRBC-")),
            "no FRBC rule identifier may escape from a non-FRBC message: {report}"
        );
    }
}

#[test]
fn every_rule_in_the_catalogue_has_a_case() {
    let covered: BTreeSet<&str> = cases()
        .iter()
        .chain(engine_cases().iter())
        .map(|(rule, _)| rule.as_str())
        .collect();
    let uncovered: Vec<&str> = rules::RULES
        .iter()
        .map(|r| r.id.as_str())
        .filter(|id| !covered.contains(id))
        .collect();
    assert!(
        uncovered.is_empty(),
        "these rules are in the catalogue with nothing to fire them: {uncovered:#?}"
    );
}

#[test]
fn the_catalogue_is_the_size_the_documentation_claims() {
    // A number that cannot be moved by relabelling: it is the length of the table.
    assert_eq!(rules::RULES.len(), 70);
    let errors = rules::RULES
        .iter()
        .filter(|r| r.severity == s2_kit::validate::Severity::Error)
        .count();
    let warnings = rules::RULES.len() - errors;
    assert_eq!((errors, warnings), (47, 23));
}

#[test]
fn a_rule_that_needs_context_says_so() {
    // If a rule is marked as needing context, an empty context must not fire it — that
    // is what makes `Context::empty()` safe to use on a lone JSON file.
    for (rule, _) in cases() {
        let Some(entry) = rule.rule() else { continue };
        if !entry.needs_context {
            continue;
        }
        // The case above built its own context; here we only assert the marking is
        // consistent with the rule being absent from a bare intra-message check of a
        // well-formed message.
        let harmless = alone(frbc::StorageStatus {
            message_id: id("m1"),
            present_fill_level: 50.0,
        });
        assert!(!harmless.contains(rule), "{rule} fired with no context");
    }
}

#[test]
fn the_state_rules_are_what_a_session_actually_answers_with() {
    // The two state rules exist to be sent back to a peer, so they are checked through
    // a real session rather than through a hand-built context.
    let mut c = Conversation::new(
        RmConfig::default(),
        s2_kit::testing::battery_details(),
        CemConfig::default(),
    );
    c.open();
    let early = encode(&Message::from(charge("i1", 0.5, c.now))).unwrap();
    let inbound = c.rm.handle_text(&early, c.now);
    assert!(inbound.report.contains(rules::NOT_ALLOWED_IN_STATE));

    // And a role violation: a CEM does not send a system description.
    c.cem
        .select_control_type(ControlType::FillRateBasedControl, c.now)
        .unwrap();
    c.pump();
    let wrong_way = encode(&Message::from(battery_system(c.now))).unwrap();
    let inbound = c.cem.handle_text(&wrong_way, c.now);
    assert!(inbound.accepted(), "an RM description is fine at a CEM");
    let inbound = c.rm.handle_text(&wrong_way, c.now);
    assert!(inbound.report.contains(rules::NOT_ALLOWED_FOR_ROLE));
}

#[test]
fn a_profile_whose_containers_cannot_all_fit_is_reported() {
    // Containers run in the order the profile lists them, so the window has to hold all
    // of them end to end. Checking each container against the *whole* window — which is
    // all the rule used to do — sees nothing wrong with three one-hour containers in a
    // two-hour window, and a CEM discovers it only when it tries to schedule them.
    let hour = Duration::from_secs(3600);
    let container = |name: &'static str| ppbc::PowerSequenceContainer {
        id: id(name),
        power_sequences: vec![ppbc::PowerSequence {
            id: id("sq"),
            elements: vec![ppbc::PowerSequenceElement {
                duration: hour,
                power_values: vec![PowerForecastValue::expected(2000.0, q())],
            }],
            is_interruptible: false,
            max_pause_before: None,
            abnormal_condition_only: false,
        }],
    };
    let profile =
        |end: &str, containers: Vec<ppbc::PowerSequenceContainer>| ppbc::PowerProfileDefinition {
            message_id: id("m1"),
            id: id("p1"),
            start_time: now(),
            end_time: at(end),
            power_sequence_containers: containers,
        };

    // Three hours of work in a two-hour window: every container fits on its own.
    let report = alone(profile(
        "2024-01-01T14:00:00Z",
        vec![container("c1"), container("c2"), container("c3")],
    ));
    assert!(
        report.contains(rules::PPBC_WINDOW_TOO_SHORT),
        "three one-hour containers do not fit two hours: {report}"
    );

    // Four hours of window, and the same three containers fit with room to spare.
    let report = alone(profile(
        "2024-01-01T16:00:00Z",
        vec![container("c1"), container("c2"), container("c3")],
    ));
    assert!(
        !report.contains(rules::PPBC_WINDOW_TOO_SHORT),
        "three hours of work fits a four-hour window: {report}"
    );

    // And `model::schedule` agrees with the validator about both, which is the point of
    // having the rule read the same way the scheduler does.
    let chosen = [
        (id("c1"), id("sq")),
        (id("c2"), id("sq")),
        (id("c3"), id("sq")),
    ];
    let containers = vec![container("c1"), container("c2"), container("c3")];
    assert!(!s2_kit::model::is_schedulable(
        &profile("2024-01-01T14:00:00Z", containers.clone()),
        &chosen
    ));
    assert!(s2_kit::model::is_schedulable(
        &profile("2024-01-01T16:00:00Z", containers),
        &chosen
    ));
}

/// Every array the schema bounds, one item too long and one too short.
#[test]
fn every_array_bound_in_the_schema_is_enforced() {
    use s2_kit::schema::{self, Kind};
    use serde_json::Value;

    /// Every bounded array inside `value`: its owner, its property and its JSON pointer.
    fn arrays(value: &Value, owner: &str, at: &str, out: &mut Vec<(String, String, String)>) {
        let spec = schema::type_spec(owner).expect("a type in the table");
        for property in spec.properties {
            let Some(child) = value.get(property.name) else {
                continue;
            };
            let here = format!("{at}/{}", property.name);
            if property.kind.bounds().is_some() {
                out.push((owner.into(), property.name.into(), here.clone()));
            }
            match property.kind {
                Kind::Object(inner) => arrays(child, inner, &here, out),
                Kind::ObjectArray(inner, _) => {
                    for (i, item) in child.as_array().into_iter().flatten().enumerate() {
                        arrays(item, inner, &format!("{here}/{i}"), out);
                    }
                }
                _ => {}
            }
        }
    }

    let mut covered = BTreeSet::new();
    let mut missed = BTreeSet::new();
    for message in s2_kit::testing::every_message() {
        let whole = serde_json::to_value(&message).unwrap();
        let mut found = Vec::new();
        arrays(&whole, message.kind().as_str(), "", &mut found);
        for (owner, property, pointer) in found {
            let bounds = schema::type_spec(&owner)
                .and_then(|t| t.property(&property))
                .and_then(|p| p.kind.bounds())
                .unwrap();
            let item = whole.pointer(&pointer).unwrap()[0].clone();
            let too_long = bounds.max.map(|max| max + 1);
            let too_short = bounds.min.and_then(|min| min.checked_sub(1));
            for len in [too_long, too_short].into_iter().flatten() {
                if item.is_null() && len > 0 {
                    continue; // the example is empty; another instance has to cover it
                }
                let mut value = whole.clone();
                *value.pointer_mut(&pointer).unwrap() =
                    Value::Array(vec![item.clone(); usize::try_from(len).unwrap()]);
                let report = serde_json::from_value::<Message>(value)
                    .unwrap()
                    .validate(&Context::empty());
                covered.insert((owner.clone(), property.clone()));
                if !report
                    .violations()
                    .iter()
                    .any(|v| v.rule == rules::ARRAY_BOUNDS && v.path == pointer)
                {
                    missed.insert(format!("{owner}.{property} with {len} items"));
                }
            }
        }
    }
    assert!(missed.is_empty(), "not enforced: {missed:#?}");

    let bounded: BTreeSet<_> = schema::TYPES
        .iter()
        .flat_map(|t| t.properties.iter().map(move |p| (t.name, p)))
        .filter(|(_, p)| p.kind.bounds().is_some())
        .map(|(owner, p)| (owner.to_owned(), p.name.to_owned()))
        .collect();
    assert_eq!(covered, bounded, "every_message() must reach every array");
}

fn transition(name: &str, from: &str, to: &str) -> Transition {
    Transition {
        id: id(name),
        from: id(from),
        to: id(to),
        start_timers: vec![],
        blocking_timers: vec![],
        transition_costs: None,
        transition_duration: None,
        abnormal_condition_only: false,
    }
}

/// Validates an instruction to `om2` while `a1` is in `om1`, with `timer0` running until
/// ten minutes from now.
fn instruct_om2(transitions: Vec<Transition>, instruction: frbc::Instruction) -> Report {
    let system = frbc_system(
        vec![
            frbc_mode("om1", vec![(0.0, 100.0)]),
            frbc_mode("om2", vec![(0.0, 100.0)]),
        ],
        transitions,
    );
    let active = [(id("a1"), id("om1"))];
    let timers = [TimerState {
        actuator: id("a1"),
        timer: id("timer0"),
        finished_at: at("2024-01-01T12:10:00Z"),
    }];
    with(
        instruction,
        &Context {
            frbc: Some(&system),
            active_modes: Some(&active),
            timers: Some(&timers),
            now: Some(now()),
            ..Context::empty()
        },
    )
}

fn blocked_by_timer0(name: &str) -> Transition {
    Transition {
        blocking_timers: vec![id("timer0")],
        ..transition(name, "om1", "om2")
    }
}

#[test]
fn a_timer_is_judged_when_the_instruction_executes() {
    let instruct_at = |when: &str| {
        instruct_om2(
            vec![blocked_by_timer0("t1")],
            frbc::Instruction {
                execution_time: at(when),
                ..frbc_instruction("om2", 0.5)
            },
        )
    };
    let blocked = |when| instruct_at(when).contains(rules::BLOCKED_BY_TIMER);
    assert!(blocked("2024-01-01T12:05:00Z"));
    assert!(
        !blocked("2024-01-01T12:10:00Z"),
        "the timer is done by then"
    );
    // "When the specified execution time is in the past, execution must start as soon as
    // possible", so the past is now.
    assert!(blocked("2024-01-01T11:00:00Z"));
}

#[test]
fn any_one_usable_transition_is_enough() {
    let abnormal = Transition {
        abnormal_condition_only: true,
        ..transition("t1", "om1", "om2")
    };
    let free = transition("t2", "om1", "om2");
    let instruction = || frbc_instruction("om2", 0.5);

    let report = instruct_om2(vec![abnormal.clone(), free.clone()], instruction());
    assert!(report.is_empty(), "{report}");
    let report = instruct_om2(vec![blocked_by_timer0("t3"), free], instruction());
    assert!(report.is_empty(), "{report}");

    let report = instruct_om2(vec![abnormal, blocked_by_timer0("t3")], instruction());
    assert!(!report.has_errors(), "{report}");
    assert!(report.contains(rules::BLOCKED_BY_TIMER));
}

#[test]
fn power_constraints_are_judged_when_the_instruction_executes() {
    let judge = |from: &str, until: Option<&str>, execution: &str| {
        let constraints = [pebc::PowerConstraints {
            valid_from: at(from),
            valid_until: until.map(at),
            ..pebc_constraints(false)
        }];
        with(
            pebc::Instruction {
                execution_time: at(execution),
                ..pebc_instruction(-1000.0)
            },
            &Context {
                pebc_constraints: Some(&constraints),
                now: Some(now()),
                ..Context::empty()
            },
        )
    };
    // Planned ahead: not in force yet, and in force when it matters.
    let report = judge("2024-01-01T13:00:00Z", None, "2024-01-01T13:00:00Z");
    assert!(report.is_empty(), "{report}");
    // In force now, and expired by the time the envelope starts.
    let report = judge(
        "2024-01-01T11:00:00Z",
        Some("2024-01-01T13:00:00Z"),
        "2024-01-01T14:00:00Z",
    );
    assert!(!report.is_empty());
}

#[test]
fn a_sequence_for_abnormal_conditions_needs_one() {
    let mut profile = ppbc_profile(true);
    profile.power_sequence_containers[0].power_sequences[0].abnormal_condition_only = true;
    let profiles = [profile];
    let ctx = Context {
        ppbc_profiles: Some(&profiles),
        ..Context::empty()
    };
    let schedule = |abnormal_condition| ppbc::ScheduleInstruction {
        message_id: id("m2"),
        id: id("i1"),
        power_profile_id: id("p1"),
        sequence_container_id: id("c1"),
        power_sequence_id: id("s1"),
        execution_time: now(),
        abnormal_condition,
    };
    assert!(with(schedule(false), &ctx).contains(rules::ABNORMAL_ONLY));
    assert!(with(schedule(true), &ctx).is_empty());
}

#[test]
fn a_profile_status_must_be_about_something_the_profile_has() {
    let profiles = [ppbc_profile(true)];
    let judge = |profile: &str, container: &str, sequence: &str| {
        with(
            ppbc::PowerProfileStatus {
                message_id: id("m1"),
                sequence_container_status: vec![ppbc::PowerSequenceContainerStatus {
                    power_profile_id: id(profile),
                    sequence_container_id: id(container),
                    selected_sequence_id: Some(id(sequence)),
                    progress: None,
                    status: ppbc::PowerSequenceStatus::Scheduled,
                }],
            },
            &Context {
                ppbc_profiles: Some(&profiles),
                ..Context::empty()
            },
        )
    };
    assert!(judge("p1", "c1", "s1").is_empty());
    assert!(judge("p1", "c1", "nope").has_errors());
    assert!(judge("p1", "nope", "s1").has_errors());
    // The profile may have expired or been revoked while the status was on its way.
    let report = judge("nope", "c1", "s1");
    assert!(!report.is_empty() && !report.has_errors(), "{report}");
}

#[test]
fn none_published_is_not_the_same_as_unknown() {
    let judge = |table| {
        with(
            pebc_instruction(-1000.0),
            &Context {
                pebc_constraints: table,
                ..Context::empty()
            },
        )
    };
    assert!(
        judge(None).is_empty(),
        "nothing is known, so nothing is said"
    );
    assert!(judge(Some(&[])).contains(rules::PEBC_UNKNOWN_CONSTRAINTS));
}

#[test]
fn bands_may_be_listed_in_any_order() {
    let of = |bands| alone(frbc_system(vec![frbc_mode("om1", bands)], vec![]));
    let descending = of(vec![(50.0, 100.0), (0.0, 50.0)]);
    assert!(descending.is_empty(), "{descending}");
    let shuffled = of(vec![(50.0, 75.0), (0.0, 50.0), (75.0, 100.0)]);
    assert!(shuffled.is_empty(), "{shuffled}");
    let gap = of(vec![(60.0, 100.0), (0.0, 50.0)]);
    assert!(gap.contains(rules::FRBC_ELEMENTS_CONTIGUOUS));
}

#[test]
fn a_range_is_ordered_only_where_the_standard_says_so() {
    let falling = NumberRange::new(0.0, -5.0);
    let report = alone(ddbc::PresentDemandStatus {
        message_id: id("m1"),
        present_demand_rate: falling,
    });
    assert!(report.is_empty(), "{report}");

    let mut system = frbc_system(vec![frbc_mode("om1", vec![(0.0, 100.0)])], vec![]);
    system.storage.fill_level_range = NumberRange::new(100.0, 0.0);
    let report = alone(system);
    assert!(report.is_empty(), "{report}");
}

#[test]
fn only_the_owner_of_an_object_may_revoke_it() {
    use EnergyManagementRole::{Cem, Rm};

    let revoke = |sender, object_type| {
        with(
            RevokeObject {
                message_id: id("m1"),
                object_type,
                object_id: id("x1"),
            },
            &Context::empty()
                .sent_by(sender)
                .active(ControlType::FillRateBasedControl),
        )
    };
    assert!(revoke(Cem, RevokableObjects::FrbcInstruction).is_empty());
    assert!(revoke(Rm, RevokableObjects::FrbcSystemDescription).is_empty());
    assert!(revoke(Cem, RevokableObjects::FrbcSystemDescription).has_errors());
    assert!(revoke(Rm, RevokableObjects::FrbcInstruction).has_errors());
}
