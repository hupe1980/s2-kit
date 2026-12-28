//! The semantic validator: everything JSON Schema cannot say.
//!
//! Fill-level bands that leave a gap, an envelope outside the published bounds or an
//! instruction naming an actuator that does not exist all match the schema. They are what
//! `INVALID_CONTENT` is for: "Message contents is invalid (e.g. contains a non-existing
//! ID)."
//!
//! # Three layers
//!
//! | Layer | Answered by | A failure becomes |
//! |---|---|---|
//! | Is it JSON, and does it match the schema? | [`crate::codec`] | `INVALID_DATA` / `INVALID_MESSAGE` |
//! | Is it internally consistent? | this module, with [`Context::empty`] | `INVALID_CONTENT` |
//! | Is it consistent with the session? | this module, with a full [`Context`] | `INVALID_CONTENT` |
//!
//! # Severity
//!
//! An [`Error`](Severity::Error) is a requirement the standard states plainly. A
//! [`Warning`](Severity::Warning) is one it leaves ambiguous, and never refuses traffic:
//! another conforming implementation may read the same silence differently.
//!
//! ```
//! use s2_kit::prelude::*;
//! use s2_kit::validate::{Context, Validate, rules};
//!
//! let message = decode(
//!     r#"{"message_type":"FRBC.Instruction","message_id":"m1","id":"i1",
//!         "actuator_id":"a1","operation_mode":"om1","operation_mode_factor":1.3,
//!         "execution_time":"2019-08-24T14:15:22Z","abnormal_condition":false}"#,
//! )?;
//!
//! let report = message.validate(&Context::empty());
//! assert!(report.has_errors());
//! assert_eq!(report.first_error().unwrap().rule, rules::FACTOR_RANGE);
//! // The rule identifier is what travels in the reception status we send back.
//! assert!(report.diagnostic_label().unwrap().starts_with("S2-NUM-004"));
//! # Ok::<(), s2_kit::DecodeError>(())
//! ```

pub mod rules;
pub mod state;

mod messages;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Display;

use crate::message::MessageKind;
use crate::model::{resolve_transition, timer_label};
use crate::schema::ArrayBounds;
use crate::types::common::{
    CommodityQuantity, ControlType, EnergyManagementRole, InstructionStatus, NumberRange,
    ReceptionStatusValues, ResourceManagerDetails, RevokableObjects, Timer, Transition,
};
use crate::types::{Duration, Id, Timestamp, WireProfile, ddbc, frbc, ombc, pebc, ppbc};

pub use crate::schema::Path;
pub use rules::Rule;
pub use state::{Allowance, Phase, allowed};

/// A stable rule identifier, such as `S2-FRBC-004`.
///
/// Identifiers never change meaning. They are printed in the
/// `diagnostic_label` of every failing reception status this crate sends, and listed in
/// the published [rule catalogue](https://hupe1980.github.io/s2-kit/reference/rules/).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuleId(pub &'static str);

impl RuleId {
    /// The identifier as a string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }

    /// The catalogue entry, if this is a known rule.
    #[must_use]
    pub fn rule(self) -> Option<&'static Rule> {
        Rule::find(self)
    }
}

impl core::fmt::Display for RuleId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.0)
    }
}

/// Whether breaking a rule makes a message invalid, or merely suspect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    /// The standard states the requirement plainly.
    Error,
    /// The standard is ambiguous, silent or self-contradictory here.
    Warning,
}

/// One thing that is wrong with a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// Which rule was broken.
    pub rule: RuleId,
    /// How seriously.
    pub severity: Severity,
    /// A JSON pointer to the offending value, `""` for the message as a whole.
    pub path: String,
    /// What is wrong, in a sentence.
    pub message: String,
    /// The identifiers involved, so a tool can link them.
    pub related: Vec<Id>,
}

impl core::fmt::Display for Violation {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.path.is_empty() {
            write!(f, "{}: {}", self.rule, self.message)
        } else {
            write!(f, "{} at {}: {}", self.rule, self.path, self.message)
        }
    }
}

/// What is wrong with one message.
///
/// Holds at most [`Report::MAX_VIOLATIONS`]: a peer decides how many mistakes one message
/// contains, and nobody reads the ten thousandth. See [`Report::is_truncated`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Report {
    violations: Vec<Violation>,
    truncated: bool,
}

impl Report {
    /// The most violations one report lists.
    pub const MAX_VIOLATIONS: usize = 64;

    /// An empty report.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            violations: Vec::new(),
            truncated: false,
        }
    }

    /// Record a violation. The severity comes from the catalogue.
    pub fn push(&mut self, rule: RuleId, path: impl Display, message: impl Display) {
        self.push_related(rule, path, message, []);
    }

    /// Record a violation that involves particular identifiers.
    ///
    /// `path` and `message` are written out only if the violation is kept.
    pub fn push_related(
        &mut self,
        rule: RuleId,
        path: impl Display,
        message: impl Display,
        related: impl IntoIterator<Item = Id>,
    ) {
        let severity = || rule.rule().map_or(Severity::Error, |r| r.severity);
        if self.make_room(severity) {
            self.violations.push(Violation {
                rule,
                severity: severity(),
                path: path.to_string(),
                message: message.to_string(),
                related: related.into_iter().collect(),
            });
        }
    }

    /// Whether another violation of this severity fits. In a full report an error takes
    /// the place of a warning, so that what refuses a message is never what was cut.
    fn make_room(&mut self, severity: impl Fn() -> Severity) -> bool {
        if self.violations.len() < Self::MAX_VIOLATIONS {
            return true;
        }
        self.truncated = true;
        let last_warning = self
            .violations
            .iter()
            .rposition(|v| v.severity == Severity::Warning);
        match last_warning {
            Some(at) if severity() == Severity::Error => {
                self.violations.remove(at);
                true
            }
            _ => false,
        }
    }

    /// Whether more was wrong than the report lists.
    #[must_use]
    pub const fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Every violation, errors and warnings alike.
    #[must_use]
    pub fn violations(&self) -> &[Violation] {
        &self.violations
    }

    /// Only the errors.
    pub fn errors(&self) -> impl Iterator<Item = &Violation> {
        self.violations
            .iter()
            .filter(|v| v.severity == Severity::Error)
    }

    /// Only the warnings.
    pub fn warnings(&self) -> impl Iterator<Item = &Violation> {
        self.violations
            .iter()
            .filter(|v| v.severity == Severity::Warning)
    }

    /// Whether anything at all was reported.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.violations.is_empty()
    }

    /// Whether the message should be refused.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.errors().next().is_some()
    }

    /// The first error, which is the one worth telling the peer about.
    #[must_use]
    pub fn first_error(&self) -> Option<&Violation> {
        self.errors().next()
    }

    /// Whether a particular rule fired.
    #[must_use]
    pub fn contains(&self, rule: RuleId) -> bool {
        self.violations.iter().any(|v| v.rule == rule)
    }

    /// Every rule that fired, in order.
    pub fn fired(&self) -> impl Iterator<Item = RuleId> + '_ {
        self.violations.iter().map(|v| v.rule)
    }

    /// The reception status a receiver should answer with.
    #[must_use]
    pub fn reception_status(&self) -> ReceptionStatusValues {
        if self.has_errors() {
            ReceptionStatusValues::InvalidContent
        } else {
            ReceptionStatusValues::Ok
        }
    }

    /// The `diagnostic_label` for that reception status: the first error, rule
    /// identifier first, so that errors are greppable across a fleet.
    #[must_use]
    pub fn diagnostic_label(&self) -> Option<String> {
        self.first_error().map(ToString::to_string)
    }

    /// Fold another report into this one.
    pub fn extend(&mut self, other: Report) {
        self.truncated |= other.truncated;
        for violation in other.violations {
            if self.make_room(|| violation.severity) {
                self.violations.push(violation);
            }
        }
    }
}

impl core::fmt::Display for Report {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for (i, v) in self.violations.iter().enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            write!(f, "{v}")?;
        }
        if self.truncated {
            write!(f, "\n(there is more wrong, not listed here)")?;
        }
        Ok(())
    }
}

/// When one timer of one actuator finishes.
///
/// A three-field struct rather than a `(Id, Timestamp)` pair because timer identifiers
/// are **not** unique on their own. `S2J schemas/Timer.id`: "Must be unique in the scope
/// of the OMBC.SystemDescription, FRBC.ActuatorDescription or DDBC.ActuatorDescription in
/// which it is used" — so an FRBC system with two actuators may legally call a timer
/// `timer1` on each, and a table keyed by the identifier alone would let one actuator's
/// running timer block the other's transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerState {
    /// The actuator whose timer this is.
    ///
    /// [`Id::NIL`] for OMBC, whose timers belong to the `OMBC.SystemDescription` itself
    /// rather than to an actuator — the same stand-in
    /// [`Context::active_modes`] uses for OMBC's single state machine.
    pub actuator: Id,
    /// The timer.
    pub timer: Id,
    /// When it finishes. In the past means it has finished; "if the timer was never
    /// started, the value can be an arbitrary DateTimeStamp in the past", so a timer
    /// nobody has reported on is not the same as a finished one.
    pub finished_at: Timestamp,
}

/// What the cross-message rules need to know.
///
/// Every table is an `Option`, and the difference matters: `None` is "not known", which
/// skips the rules that need it, and `Some(&[])` is "there are none", which makes any
/// reference into it wrong. [`Context::empty`] knows nothing, so it runs only the rules
/// that need no more than the message.
///
/// Not `#[non_exhaustive]`, so that `Context { frbc: Some(&system), ..Context::empty() }`
/// works outside this crate.
#[derive(Debug, Clone, Copy, Default)]
pub struct Context<'a> {
    /// The negotiated wire profile.
    pub profile: WireProfile,
    /// Which role sent the message being validated.
    pub sender: Option<EnergyManagementRole>,
    /// Where the session has got to: negotiating, connected, or a control type active.
    ///
    /// The row of `S2C §State of communication` this message is being judged against.
    pub phase: Phase,
    /// Whether the session is running under S2 Connect, where the handshake messages
    /// must not appear.
    pub s2_connect: bool,
    /// The resource's details, once it has sent them.
    pub details: Option<&'a ResourceManagerDetails>,
    /// The effective FRBC system description.
    pub frbc: Option<&'a frbc::SystemDescription>,
    /// The effective OMBC system description.
    pub ombc: Option<&'a ombc::SystemDescription>,
    /// The effective DDBC system description.
    pub ddbc: Option<&'a ddbc::SystemDescription>,
    /// Power constraints currently published.
    pub pebc_constraints: Option<&'a [pebc::PowerConstraints]>,
    /// Power profiles currently published.
    pub ppbc_profiles: Option<&'a [ppbc::PowerProfileDefinition]>,
    /// Instruction identifiers the CEM has already used.
    pub instructions: Option<&'a [Id]>,
    /// `(message_id, instruction_id)` for each of them, so that a status update naming
    /// the wrong one of the two can say which mistake was made.
    pub instruction_messages: Option<&'a [(Id, Id)]>,
    /// The latest status of each instruction.
    pub instruction_statuses: Option<&'a [(Id, InstructionStatus)]>,
    /// Objects published this session, and so revokable.
    pub published: Option<&'a [(RevokableObjects, Id)]>,
    /// The operation mode each actuator is in, keyed by actuator (`Id::NIL` for OMBC,
    /// which has a single machine).
    pub active_modes: Option<&'a [(Id, Id)]>,
    /// When each actuator's timers finish.
    pub timers: Option<&'a [TimerState]>,
    /// The present fill level, once the storage has reported one.
    pub fill_level: Option<f64>,
    /// The local clock, for the skew rule.
    pub now: Option<Timestamp>,
    /// How far a peer's clock may differ before it is worth reporting.
    pub skew_tolerance: Duration,
}

impl<'a> Context<'a> {
    /// A context that knows nothing, so only the intra-message rules run.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            skew_tolerance: Duration::from_secs(30),
            ..Self::default()
        }
    }

    /// With the resource's details, which several rules need.
    #[must_use]
    pub fn with_details(mut self, details: &'a ResourceManagerDetails) -> Self {
        self.details = Some(details);
        self
    }

    /// With a clock, which the timer and skew rules need.
    #[must_use]
    pub fn at(mut self, now: Timestamp) -> Self {
        self.now = Some(now);
        self
    }

    /// With the role that sent the message, which the state rules need.
    #[must_use]
    pub fn sent_by(mut self, sender: EnergyManagementRole) -> Self {
        self.sender = Some(sender);
        self
    }

    /// With a control type active, which the state rules need.
    #[must_use]
    pub fn active(mut self, control_type: ControlType) -> Self {
        self.phase = Phase::selected(control_type);
        self
    }

    /// With the session in a particular phase, which the state rules need.
    #[must_use]
    pub const fn in_phase(mut self, phase: Phase) -> Self {
        self.phase = phase;
        self
    }

    /// The control type that is active, if one that can be instructed is.
    #[must_use]
    pub const fn active_control_type(&self) -> Option<ControlType> {
        self.phase.active_control_type()
    }

    /// When an instruction takes effect: "When the specified execution time is in the past,
    /// execution must start as soon as possible." `None` without a clock.
    fn effective(&self, execution_time: Timestamp) -> Option<Timestamp> {
        self.now.map(|now| now.max(execution_time))
    }

    fn active_mode_of(&self, actuator: &Id) -> Option<Id> {
        self.active_modes?
            .iter()
            .find(|(a, _)| a == actuator)
            .map(|(_, m)| *m)
    }
}

/// Something that can be checked against the standard's semantics.
pub trait Validate {
    /// Check, recording everything wrong at `path` and below.
    fn validate_at(&self, path: Path<'_>, ctx: &Context<'_>, out: &mut Report);

    /// Check, returning a fresh report.
    fn validate(&self, ctx: &Context<'_>) -> Report {
        let mut report = Report::new();
        self.validate_at(Path::Root, ctx, &mut report);
        report
    }
}

/// The rule catalogue as Markdown, for the documentation site and `s2-kit rules`.
///
/// Generated rather than written, so the document and the code cannot disagree about
/// which rules exist or how severe they are.
#[must_use]
#[allow(clippy::format_push_string)] // a few dozen rows; clarity beats the allocation
pub fn rules_markdown() -> String {
    let mut out = String::from(
        "# Rule catalogue\n\n\
         Generated from `s2_kit::validate::rules::RULES` — do not edit.\n\n\
         Every rule names its source. An **error** is a requirement the\n\
         standard states plainly; a **warning** is one it leaves ambiguous, silent or\n\
         self-contradictory, and never refuses traffic. The identifier travels in the\n\
         `diagnostic_label` of every failing `ReceptionStatus` this crate sends.\n\n",
    );
    let errors = rules::RULES
        .iter()
        .filter(|r| r.severity == Severity::Error)
        .count();
    out.push_str(&format!(
        "{} rules: {} errors, {} warnings.\n\n",
        rules::RULES.len(),
        errors,
        rules::RULES.len() - errors
    ));
    out.push_str("| Rule | Severity | Needs session | Checks | Source |\n|---|---|---|---|---|\n");
    for rule in rules::RULES {
        out.push_str(&format!(
            "| `{}` | {} | {} | {} | {} |\n",
            rule.id,
            match rule.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
            },
            if rule.needs_context { "yes" } else { "no" },
            rule.summary,
            rule.source.replace('|', "\\|")
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Shared checks
// ---------------------------------------------------------------------------

/// A number that cannot be encoded is not a number S2 can carry.
fn check_finite(value: f64, path: Path<'_>, out: &mut Report) {
    if !value.is_finite() {
        out.push(
            rules::NON_FINITE,
            path,
            format_args!("{value} cannot be represented in JSON"),
        );
    }
}

/// A range with no stated order, so only finiteness is checked.
///
/// Usually the values at factor 0 and at factor 1 (`S2J schemas/
/// FRBC.OperationModeElement.fill_rate`), and for a discharging battery the second is the
/// smaller one.
fn check_unordered(range: NumberRange, path: Path<'_>, out: &mut Report) {
    check_finite(range.start_of_range, path.child("start_of_range"), out);
    check_finite(range.end_of_range, path.child("end_of_range"), out);
}

/// A range whose start must not be after its end, where the standard says so.
fn check_range(range: NumberRange, path: Path<'_>, out: &mut Report) {
    check_unordered(range, path, out);
    if range.start_of_range > range.end_of_range {
        out.push(
            rules::RANGE_ORDER,
            path,
            format_args!(
                "start_of_range {} is after end_of_range {}",
                range.start_of_range, range.end_of_range
            ),
        );
    }
}

/// A band whose start must be *strictly* below its end, as fill-level bands are.
fn check_band(range: NumberRange, path: Path<'_>, out: &mut Report) {
    check_unordered(range, path, out);
    if range.start_of_range >= range.end_of_range {
        out.push(
            rules::RANGE_STRICT_ORDER,
            path,
            format_args!(
                "fill level band {}..{} is empty; the start must be below the end",
                range.start_of_range, range.end_of_range
            ),
        );
    }
}

fn check_factor(factor: f64, path: Path<'_>, out: &mut Report) {
    check_finite(factor, path, out);
    if factor.is_finite() && !(0.0..=1.0).contains(&factor) {
        out.push(
            rules::FACTOR_RANGE,
            path,
            format_args!("operation mode factor {factor} is outside [0, 1]"),
        );
    }
}

/// Checks an array against the `minItems` and `maxItems` the schema gives it.
///
/// Used through [`bounded!`], which looks the bounds up at compile time.
fn check_array(bounds: ArrayBounds, len: usize, path: Path<'_>, out: &mut Report) {
    if bounds.accepts(len as u64) {
        return;
    }
    let min = bounds.min.unwrap_or(0);
    match bounds.max {
        Some(max) => out.push(
            rules::ARRAY_BOUNDS,
            path,
            format_args!("{len} items, but the schema allows {min}..={max}"),
        ),
        None => out.push(
            rules::ARRAY_BOUNDS,
            path,
            format_args!("{len} items, but the schema asks for at least {min}"),
        ),
    }
}

/// `bounded!(items, "Owner", "property", path, out)`: [`check_array`] with the bounds of
/// `Owner.property`. A name the schema does not have fails to compile.
macro_rules! bounded {
    ($items:expr, $owner:literal, $property:literal, $path:expr, $out:expr) => {
        $crate::validate::check_array(
            const { $crate::schema::array_bounds($owner, $property) },
            $items.len(),
            $path.child($property),
            $out,
        )
    };
}
use bounded;

/// Which quantities have been seen, without allocating.
#[derive(Default)]
struct Quantities(u16);

impl Quantities {
    /// Adds one, and says whether it was new.
    fn insert(&mut self, quantity: CommodityQuantity) -> bool {
        let bit = 1 << quantity as u16;
        let new = self.0 & bit == 0;
        self.0 |= bit;
        new
    }
}

/// "at most one item per commodity_quantity", which appears on every power array.
fn check_unique_quantities(
    quantities: impl IntoIterator<Item = CommodityQuantity>,
    path: Path<'_>,
    out: &mut Report,
) {
    let mut seen = Quantities::default();
    let mut per_phase = false;
    let mut symmetric = false;
    for q in quantities {
        if !seen.insert(q) {
            out.push(
                rules::ONE_VALUE_PER_QUANTITY,
                path,
                format_args!("{} appears more than once", q.as_str()),
            );
        }
        per_phase |= q.is_per_phase_electric();
        symmetric |= q == CommodityQuantity::ElectricPower3PhaseSymmetric;
    }
    if per_phase && symmetric {
        out.push(
            rules::PHASE_EXCLUSIVITY,
            path,
            "per-phase and three-phase-symmetric electric power are both present; \
             a CEM cannot tell whether to add them or choose between them",
        );
    }
}

/// Identifiers must be unique within the scope the standard names.
///
/// Returns them sorted, for [`check_transitions`] to search.
fn check_unique_ids<'i>(
    ids: impl Iterator<Item = &'i Id>,
    scope: &str,
    path: Path<'_>,
    out: &mut Report,
) -> Vec<&'i Id> {
    let mut sorted: Vec<&Id> = ids.collect();
    sorted.sort_unstable();
    for pair in sorted.windows(2) {
        if let [a, b] = pair
            && a == b
        {
            out.push_related(
                rules::DUPLICATE_ID,
                path,
                format_args!("{a} appears more than once within {scope}"),
                [**a],
            );
        }
    }
    sorted
}

/// Bands must tile their range with no gap and no overlap, in whatever order they are
/// listed: the standard asks for "contiguous", not for ascending.
fn check_contiguous(
    bands: impl Iterator<Item = NumberRange> + Clone,
    rule: RuleId,
    path: Path<'_>,
    out: &mut Report,
) {
    if bands.clone().any(|band| !band.is_finite()) {
        return; // reported already, and it has no place in an order
    }
    // Nearly every message lists its bands in order, and then nothing needs sorting.
    if bands
        .clone()
        .zip(bands.clone().skip(1))
        .all(|(a, b)| touch(a, b))
    {
        return;
    }
    let mut sorted: Vec<(usize, NumberRange)> = bands.enumerate().collect();
    sorted.sort_by(|(_, a), (_, b)| a.start_of_range.total_cmp(&b.start_of_range));
    for pair in sorted.windows(2) {
        if let [(_, a), (i, b)] = pair
            && !touch(*a, *b)
        {
            out.push(
                rule,
                path.index(*i),
                format_args!(
                    "the bands are not contiguous: the one below ends at {} and this one \
                     starts at {}",
                    a.end_of_range, b.start_of_range
                ),
            );
        }
    }
}

/// Whether `b` starts where `a` ends, give or take a few ULPs: a boundary that was
/// computed on one side, such as 100/3, lands a bit away from the one written by hand.
fn touch(a: NumberRange, b: NumberRange) -> bool {
    let scale = a.end_of_range.abs().max(b.start_of_range.abs()).max(1.0);
    (a.end_of_range - b.start_of_range).abs() <= 4.0 * f64::EPSILON * scale
}

/// Confidence bands run from the lower limit up to the upper.
fn check_percentiles(bands: &[(&'static str, Option<f64>); 7], path: Path<'_>, out: &mut Report) {
    let mut previous: Option<(&str, f64)> = None;
    for (name, value) in bands {
        let Some(value) = *value else { continue };
        check_finite(value, path.child(name), out);
        if !value.is_finite() {
            continue;
        }
        if let Some((previous_name, previous_value)) = previous
            && value < previous_value
        {
            out.push(
                rules::PERCENTILE_ORDER,
                path.child(name),
                format_args!("{name} ({value}) is below {previous_name} ({previous_value})"),
            );
        }
        previous = Some((name, value));
    }
}

/// How far ahead a *scheduled* instant may be before it reads as a mistake.
const SCHEDULING_HORIZON: Duration = Duration::from_secs(365 * 86_400);

/// A timestamp that says when something *happened*, so it may be ahead of the local clock
/// by no more than [`skew_tolerance`](Context::skew_tolerance).
///
/// The past is never reported: the standard says it means "already".
fn check_observed(at: Timestamp, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
    let Some(now) = ctx.now else { return };
    let ahead = at.saturating_duration_since(now);
    if ahead > ctx.skew_tolerance {
        out.push(
            rules::TIMESTAMP_SKEW,
            path,
            format_args!(
                "{at} says something has already happened, but it is {} ms ahead of \
                 the local clock ({now}), which tolerates {} ms of skew",
                ahead.as_millis(),
                ctx.skew_tolerance.as_millis()
            ),
        );
    }
}

/// A timestamp that says when something *will* happen, checked for plausibility only.
fn check_scheduled(at: Timestamp, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
    let Some(now) = ctx.now else { return };
    if at.saturating_duration_since(now) > SCHEDULING_HORIZON {
        out.push(
            rules::TIMESTAMP_SKEW,
            path,
            format_args!("{at} is more than a year ahead of the local clock ({now})"),
        );
    }
}

/// Transitions may only name modes and timers of their own scope. Both lists are sorted.
fn check_transitions(
    transitions: &[Transition],
    modes: &[&Id],
    timers: &[&Id],
    rule: RuleId,
    path: Path<'_>,
    out: &mut Report,
) {
    for (i, transition) in transitions.iter().enumerate() {
        let at = path.index(i);
        bounded!(
            transition.start_timers,
            "Transition",
            "start_timers",
            at,
            out
        );
        bounded!(
            transition.blocking_timers,
            "Transition",
            "blocking_timers",
            at,
            out
        );
        for (field, id) in [("from", &transition.from), ("to", &transition.to)] {
            if modes.binary_search(&id).is_err() {
                out.push_related(
                    rule,
                    at.child(field),
                    format_args!("{id} is not an operation mode of this description"),
                    [*id],
                );
            }
        }
        for (field, ids) in [
            ("start_timers", &transition.start_timers),
            ("blocking_timers", &transition.blocking_timers),
        ] {
            for id in ids {
                if timers.binary_search(&id).is_err() {
                    out.push_related(
                        rule,
                        at.child(field),
                        format_args!("{id} is not a timer of this description"),
                        [*id],
                    );
                }
            }
        }
        if let Some(cost) = transition.transition_costs {
            check_finite(cost, at.child("transition_costs"), out);
        }
    }
}

/// An instruction to put a state machine in a mode.
struct ModeCheck<'a> {
    /// [`Id::NIL`] for OMBC, which has a single machine.
    actuator: Id,
    mode: Id,
    execution_time: Timestamp,
    abnormal_condition: bool,
    /// Whether the mode itself is for abnormal conditions only.
    abnormal_only: bool,
    transitions: &'a [Transition],
    timers: &'a [Timer],
}

/// Whether the mode is allowed, and whether a transition leads there when the instruction
/// takes effect.
fn check_mode_change(check: &ModeCheck<'_>, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) {
    if check.abnormal_only && !check.abnormal_condition {
        abnormal_only(check.mode, path, out);
    }

    let Some(active) = ctx.active_mode_of(&check.actuator) else {
        return;
    };
    if active == check.mode {
        // The S2 documentation, *Operation modes*: "It is not necessary for the RM to define
        // a Transition from that Operation Mode to itself."
        return;
    }

    let at = ctx.effective(check.execution_time);
    // Without a clock nothing is known to be running.
    let timers = at.and(ctx.timers).unwrap_or_default();
    let Some(best) = resolve_transition(
        check.transitions,
        (active, check.mode),
        check.abnormal_condition,
        check.actuator,
        timers,
        at.unwrap_or(check.execution_time),
    ) else {
        out.push_related(
            rules::NO_SUCH_TRANSITION,
            path,
            format_args!("no transition is described from {active} to {}", check.mode),
            [active, check.mode],
        );
        return;
    };
    if best.abnormal_only_misuse {
        // Only for an instruction that is due: which mode will be active later is a guess,
        // and a guess refuses nothing.
        if at.is_none_or(|at| ctx.now == Some(at)) {
            abnormal_only(best.transition.id, path, out);
        }
    } else if let Some(id) = best.blocked_by.first()
        && let Some(timer) = timers
            .iter()
            .find(|t| t.actuator == check.actuator && t.timer == *id)
    {
        out.push_related(
            rules::BLOCKED_BY_TIMER,
            path,
            format_args!(
                "{} {id} does not finish until {}",
                timer_label(check.timers, id).unwrap_or("timer"),
                timer.finished_at
            ),
            [*id],
        );
    }
}

/// "Indicates if this ... may only be used during an abnormal condition", and this is not.
fn abnormal_only(id: Id, path: Path<'_>, out: &mut Report) {
    out.push_related(
        rules::ABNORMAL_ONLY,
        path,
        format_args!(
            "{id} may only be used during an abnormal condition, \
             and abnormal_condition is false"
        ),
        [id],
    );
}

/// Whether the message may be sent at all. When it may not, nothing else about it matters.
fn check_envelope(kind: MessageKind, path: Path<'_>, ctx: &Context<'_>, out: &mut Report) -> bool {
    if let Some(sender) = ctx.sender {
        match state::allowed(ctx.phase, sender, kind) {
            Allowance::Yes => {}
            Allowance::WrongState => {
                out.push(
                    rules::NOT_ALLOWED_IN_STATE,
                    path,
                    format_args!(
                        "{kind} is not allowed while the session is {}",
                        ctx.phase.label()
                    ),
                );
                return false;
            }
            Allowance::WrongRole => {
                out.push(
                    rules::NOT_ALLOWED_FOR_ROLE,
                    path,
                    format_args!("{kind} is not sent by a {sender:?}"),
                );
                return false;
            }
        }
    }

    if ctx.s2_connect
        && matches!(
            kind,
            MessageKind::Handshake | MessageKind::HandshakeResponse
        )
    {
        out.push(
            rules::HANDSHAKE_UNDER_CONNECT,
            path,
            "under S2 Connect the version is negotiated during session initiation, \
             and handshake messages are redundant",
        );
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn a_report_is_ok_until_an_error_is_recorded() {
        let mut report = Report::new();
        assert!(report.is_empty());
        assert_eq!(report.reception_status(), ReceptionStatusValues::Ok);

        report.push(rules::PHASE_EXCLUSIVITY, "/values", "mixed phases");
        assert!(!report.is_empty());
        assert!(!report.has_errors(), "a warning does not refuse a message");
        assert_eq!(report.reception_status(), ReceptionStatusValues::Ok);
        assert_eq!(report.diagnostic_label(), None);

        report.push(rules::FACTOR_RANGE, "/operation_mode_factor", "1.3");
        assert!(report.has_errors());
        assert_eq!(
            report.reception_status(),
            ReceptionStatusValues::InvalidContent
        );
        assert_eq!(
            report.diagnostic_label().unwrap(),
            "S2-NUM-004 at /operation_mode_factor: 1.3"
        );
    }

    #[test]
    fn severity_comes_from_the_catalogue_not_the_call_site() {
        let mut report = Report::new();
        report.push(rules::PERCENTILE_ORDER, "", "x");
        report.push(rules::NON_FINITE, "", "y");
        assert_eq!(report.violations()[0].severity, Severity::Warning);
        assert_eq!(report.violations()[1].severity, Severity::Error);
    }

    #[test]
    fn contiguity_tolerates_arithmetic_but_not_a_gap() {
        // A boundary computed rather than written: 100/3 from one side, the sum of two
        // thirds from the other. They are the same number to any reader and a few bits
        // apart to a machine, and a rule that calls that a gap reports floating point.
        let third = 100.0 / 3.0;
        let computed = 100.0 - (100.0 / 3.0) - (100.0 / 3.0);
        let mut out = Report::new();
        check_contiguous(
            [
                NumberRange::new(0.0, third),
                NumberRange::new(100.0 - third - computed, 100.0),
            ]
            .into_iter(),
            rules::FRBC_ELEMENTS_CONTIGUOUS,
            Path::Root.child("elements"),
            &mut out,
        );
        assert!(out.is_empty(), "{out}");

        // A gap of a thousandth of a unit is still a gap.
        let mut out = Report::new();
        check_contiguous(
            [NumberRange::new(0.0, 50.0), NumberRange::new(50.001, 100.0)].into_iter(),
            rules::FRBC_ELEMENTS_CONTIGUOUS,
            Path::Root.child("elements"),
            &mut out,
        );
        assert!(out.contains(rules::FRBC_ELEMENTS_CONTIGUOUS));
    }

    #[test]
    fn contiguity_accepts_touching_bands_and_rejects_gaps_and_overlaps() {
        let mut out = Report::new();
        check_contiguous(
            [NumberRange::new(0.0, 50.0), NumberRange::new(50.0, 100.0)].into_iter(),
            rules::FRBC_ELEMENTS_CONTIGUOUS,
            Path::Root.child("elements"),
            &mut out,
        );
        assert!(out.is_empty(), "{out}");

        let mut out = Report::new();
        check_contiguous(
            [NumberRange::new(0.0, 40.0), NumberRange::new(50.0, 100.0)].into_iter(),
            rules::FRBC_ELEMENTS_CONTIGUOUS,
            Path::Root.child("elements"),
            &mut out,
        );
        assert!(out.contains(rules::FRBC_ELEMENTS_CONTIGUOUS));
        assert_eq!(out.violations()[0].path, "/elements/1");

        let mut out = Report::new();
        check_contiguous(
            [NumberRange::new(0.0, 60.0), NumberRange::new(50.0, 100.0)].into_iter(),
            rules::FRBC_ELEMENTS_CONTIGUOUS,
            Path::Root.child("elements"),
            &mut out,
        );
        assert!(out.contains(rules::FRBC_ELEMENTS_CONTIGUOUS));
    }

    #[test]
    fn array_bounds_come_from_the_generated_table() {
        let check = |len: usize, out: &mut Report| {
            bounded!(vec![(); len], "PowerForecast", "elements", Path::Root, out);
        };
        let mut out = Report::new();
        check(0, &mut out);
        assert!(out.contains(rules::ARRAY_BOUNDS));
        assert!(out.violations()[0].message.contains("1..=288"));

        let mut out = Report::new();
        check(288, &mut out);
        assert!(out.is_empty());

        let mut out = Report::new();
        check(289, &mut out);
        assert!(out.contains(rules::ARRAY_BOUNDS));
    }

    #[test]
    fn percentiles_must_ascend() {
        let mut out = Report::new();
        check_percentiles(
            &[
                ("lower_limit", Some(0.0)),
                ("lower_95", Some(1.0)),
                ("lower_68", None),
                ("expected", Some(2.0)),
                ("upper_68", None),
                ("upper_95", Some(3.0)),
                ("upper_limit", Some(4.0)),
            ],
            Path::Root.child("v"),
            &mut out,
        );
        assert!(out.is_empty(), "{out}");

        let mut out = Report::new();
        check_percentiles(
            &[
                ("lower_limit", Some(0.0)),
                ("lower_95", None),
                ("lower_68", None),
                ("expected", Some(2.0)),
                ("upper_68", Some(1.0)),
                ("upper_95", None),
                ("upper_limit", None),
            ],
            Path::Root.child("v"),
            &mut out,
        );
        assert!(out.contains(rules::PERCENTILE_ORDER));
        assert_eq!(out.violations()[0].path, "/v/upper_68");
    }

    #[test]
    fn skew_is_about_the_past_and_the_horizon_is_about_the_future() {
        use crate::types::common::{PowerMeasurement, PowerValue};

        let now: Timestamp = "2024-01-01T12:00:00Z".parse().expect("a timestamp");
        let ctx = Context {
            now: Some(now),
            skew_tolerance: Duration::from_secs(30),
            ..Context::empty()
        };
        let measured_at = |at: &str| PowerMeasurement {
            message_id: Id::new_const("m1"),
            measurement_timestamp: at.parse().expect("a timestamp"),
            values: vec![PowerValue::new(CommodityQuantity::ElectricPowerL1, 1.0)],
        };

        // A measurement says something has already happened, so half a minute of skew is
        // tolerated and a minute is not — which is what the knob is for.
        assert!(
            measured_at("2024-01-01T12:00:29Z")
                .validate(&ctx)
                .is_empty()
        );
        assert!(
            measured_at("2024-01-01T12:01:00Z")
                .validate(&ctx)
                .contains(rules::TIMESTAMP_SKEW)
        );
        // The past is never skew: "in the past means already".
        assert!(
            measured_at("2020-01-01T00:00:00Z")
                .validate(&ctx)
                .is_empty()
        );
        // And the knob really is one.
        let patient = Context {
            skew_tolerance: Duration::from_secs(3600),
            ..ctx
        };
        assert!(
            measured_at("2024-01-01T12:01:00Z")
                .validate(&patient)
                .is_empty()
        );

        // A *scheduled* instant is allowed to be in the future — that is what it is for —
        // and only an absurd one is worth a word.
        let mut out = Report::new();
        check_scheduled(
            "2024-06-01T00:00:00Z".parse().expect("a timestamp"),
            Path::Root.child("valid_from"),
            &ctx,
            &mut out,
        );
        assert!(out.is_empty(), "five months ahead is a plan, not a fault");
        let mut out = Report::new();
        check_scheduled(
            "2030-01-01T00:00:00Z".parse().expect("a timestamp"),
            Path::Root.child("valid_from"),
            &ctx,
            &mut out,
        );
        assert!(out.contains(rules::TIMESTAMP_SKEW));
    }

    #[test]
    fn mixing_phase_conventions_is_reported_once() {
        let mut out = Report::new();
        check_unique_quantities(
            [
                CommodityQuantity::ElectricPowerL1,
                CommodityQuantity::ElectricPower3PhaseSymmetric,
            ],
            Path::Root.child("values"),
            &mut out,
        );
        assert!(out.contains(rules::PHASE_EXCLUSIVITY));
        assert!(!out.has_errors(), "E12 is undocumented, so it is a warning");
    }

    #[test]
    fn a_repeated_quantity_is_an_error() {
        let mut out = Report::new();
        check_unique_quantities(
            [
                CommodityQuantity::ElectricPowerL1,
                CommodityQuantity::ElectricPowerL1,
            ],
            Path::Root.child("values"),
            &mut out,
        );
        assert!(out.contains(rules::ONE_VALUE_PER_QUANTITY));
        assert!(out.has_errors());
    }
}
