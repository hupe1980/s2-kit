//! Messages a peer should not send, and what they may cost the receiver.
//!
//! Everything here stays under the default size cap, so nothing is refused before it is
//! looked at.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::fmt::Write as _;
use std::time::{Duration as StdDuration, Instant};

use s2_kit::codec::{DecodeOptions, decode_with};
use s2_kit::prelude::*;
use s2_kit::validate::{Context, Phase, Report, Validate, rules};

/// Generous for an unoptimised build, and still far below what quadratic work takes.
const BUDGET: StdDuration = StdDuration::from_secs(3);

fn ombc(timers: usize, blocking: impl Iterator<Item = usize>) -> String {
    let timers: Vec<String> = (0..timers)
        .map(|i| format!(r#"{{"id":"t{i}","duration":1}}"#))
        .collect();
    let blocking: Vec<String> = blocking.map(|i| format!("\"t{i}\"")).collect();
    format!(
        r#"{{"message_type":"OMBC.SystemDescription","message_id":"m1","valid_from":"2024-01-01T12:00:00Z","operation_modes":[{{"id":"om","power_ranges":[{{"start_of_range":0,"end_of_range":1,"commodity_quantity":"ELECTRIC.POWER.L1"}}],"abnormal_condition_only":false}}],"transitions":[{{"id":"tr","from":"om","to":"om","start_timers":[],"blocking_timers":[{}],"abnormal_condition_only":false}}],"timers":[{}]}}"#,
        blocking.join(","),
        timers.join(",")
    )
}

fn validated_in_time(text: &str) -> Report {
    assert!(text.len() <= DecodeOptions::DEFAULT_MAX_BYTES);
    let message = decode(text).unwrap();
    let started = Instant::now();
    let report = message.validate(&Context::empty());
    let took = started.elapsed();
    assert!(took < BUDGET, "{} bytes took {took:?}", text.len());
    report
}

#[test]
fn many_timers_are_not_compared_with_each_other() {
    validated_in_time(&ombc(33_000, 0..0));
}

#[test]
fn many_references_do_not_each_scan_every_timer() {
    validated_in_time(&ombc(16_000, (0..60_000).map(|i| i % 16_000)));
}

#[test]
fn a_report_is_bounded_and_says_that_it_was_cut() {
    let report = validated_in_time(&ombc(1, (0..100_000).map(|i| i + 1)));
    assert!(report.has_errors());
    assert!(report.violations().len() <= 64);
    assert!(report.to_string().contains("not listed"), "{report}");
}

#[test]
fn warnings_never_crowd_out_the_error_that_refuses_the_message() {
    // Many warnings first, and the one error in the last element.
    let mut elements = String::new();
    for i in 0..200 {
        let second = if i == 199 { "L1" } else { "L2" };
        let _ = write!(
            elements,
            r#"{}{{"duration":1,"power_values":[{{"value_expected":1,"value_upper_limit":0,"commodity_quantity":"ELECTRIC.POWER.L1"}},{{"value_expected":1,"commodity_quantity":"ELECTRIC.POWER.{second}"}}]}}"#,
            if i == 0 { "" } else { "," }
        );
    }
    let message = decode(&format!(
        r#"{{"message_type":"PowerForecast","message_id":"m1","start_time":"2024-01-01T12:00:00Z","elements":[{elements}]}}"#
    ))
    .unwrap();
    let report = message.validate(&Context::empty());
    assert!(report.has_errors());
    assert!(report.contains(rules::ONE_VALUE_PER_QUANTITY));
    assert!(report.violations().len() <= 64);
}

#[test]
fn a_message_refused_for_its_state_or_role_is_not_examined() {
    let message = decode(&ombc(1, 0..100)).unwrap();
    for (sender, rule) in [
        (EnergyManagementRole::Rm, rules::NOT_ALLOWED_IN_STATE),
        (EnergyManagementRole::Cem, rules::NOT_ALLOWED_FOR_ROLE),
    ] {
        let ctx = Context::empty()
            .sent_by(sender)
            .in_phase(Phase::Negotiating);
        let fired: Vec<_> = message.validate(&ctx).fired().collect();
        assert_eq!(fired, [rule]);
    }
}

#[test]
fn a_refusal_names_the_message_whenever_it_carries_a_usable_id() {
    let deep = format!("{}{}", "[".repeat(300), "]".repeat(300));
    let cases = [
        r#"{"message_type":7,"message_id":"m1"}"#.to_owned(),
        r#"{"message_type":["x"],"message_id":"m1"}"#.to_owned(),
        r#"{"message_id":"m1","subject_message_id":1}"#.to_owned(),
        r#"{"message_type":"FRBC.StorageStatus","message_type":"FRBC.StorageStatus","message_id":"m1","present_fill_level":1}"#.to_owned(),
        r#"{"message_type":"FRBC.StorageStatus","message_id":"m1","message_id":"m1","present_fill_level":1}"#.to_owned(),
        format!(r#"{{"message_type":"FRBC.StorageStatus","message_id":"m1","present_fill_level":1,"x":{deep}}}"#),
    ];
    for text in cases {
        let error = decode(&text).expect_err(&text);
        let status = error.reception_status();
        assert_eq!(status.subject_message_id, "m1", "{text}: {error}");
        assert_eq!(
            status.status,
            ReceptionStatusValues::InvalidMessage,
            "{text}"
        );
    }
    // Deep nesting is not malformed JSON, so a proxy can still say which message it was.
    let text = format!(
        r#"{{"message_type":"FRBC.StorageStatus","message_id":"m1","present_fill_level":1,"x":{deep}}}"#
    );
    let error = decode_with(&text, &DecodeOptions::default().lenient()).unwrap_err();
    assert_eq!(error.reception_status().subject_message_id, "m1", "{error}");
}

#[test]
fn a_message_with_no_usable_id_was_not_understood() {
    // "Message not understood (e.g. not valid JSON, no message_id found)".
    for text in [
        r#"{"message_type":"FRBC.StorageStatus","present_fill_level":1}"#,
        r#"{"message_type":"FRBC.StorageStatus","message_id":"a b","present_fill_level":1}"#,
        // Another message's identifier is not this one's.
        r#"{"message_type":"FRBC.StorageStatus","subject_message_id":"m9","present_fill_level":1}"#,
    ] {
        let status = decode(text).unwrap_err().reception_status();
        assert_eq!(status.status, ReceptionStatusValues::InvalidData, "{text}");
        assert_eq!(status.subject_message_id, Id::NIL, "{text}");
    }
}
