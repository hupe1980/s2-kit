//! A Resource Manager that holds instructions until their `execution_time`.
//!
//! S2: "When to start. In the past means as soon as possible." These run a real
//! `CemSession` against an `RmSession` built with `RmConfig::scheduling`, on a virtual
//! clock, and check both what the application is handed and what the manager hears.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use s2_kit::prelude::*;
use s2_kit::session::{CemConfig, CemEvent, RmConfig, RmEvent};
use s2_kit::testing::{Conversation, battery_details, battery_system, charge};

fn minutes(n: u64) -> Duration {
    Duration::from_secs(n * 60)
}

/// A battery under FRBC control with its description published, scheduling at most
/// `max` instructions.
fn scheduling(max: usize) -> Conversation {
    let mut c = Conversation::new(
        RmConfig::default().scheduling(max),
        battery_details(),
        CemConfig::default(),
    );
    c.open();
    c.cem
        .select_control_type(ControlType::FillRateBasedControl, c.now)
        .unwrap();
    c.pump();
    c.rm.send(battery_system(c.now), c.now).unwrap();
    c.pump();
    c.assert_no_refusals();
    let _ = c.take_rm_events();
    let _ = c.take_cem_events();
    c
}

/// Send an FRBC instruction `id` to run at `at`.
fn instruct(c: &mut Conversation, id: &'static str, at: Timestamp) {
    let mut instruction = charge(id, 0.5, at);
    instruction.message_id = Id::parse(&format!("m-{id}")).unwrap();
    c.cem.instruct(instruction, c.now).unwrap();
    c.pump();
}

/// What the manager heard about each instruction, in order.
fn statuses(c: &mut Conversation) -> Vec<(String, InstructionStatus)> {
    c.take_cem_events()
        .into_iter()
        .filter_map(|e| match e {
            CemEvent::InstructionStatus(u) => Some((u.instruction_id.to_string(), u.status_type)),
            _ => None,
        })
        .collect()
}

/// The instructions handed to the application as due, in order.
fn due(events: &[RmEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            RmEvent::Due(i) => Some(i.id.to_string()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_future_instruction_is_accepted_now_and_started_when_due() {
    let mut c = scheduling(8);
    let at = c.now.checked_add(minutes(15)).unwrap();
    instruct(&mut c, "later", at);

    let events = c.take_rm_events();
    assert!(due(&events).is_empty(), "not due yet: {events:?}");
    assert!(
        !events.iter().any(|e| matches!(e, RmEvent::Instruction(_))),
        "scheduling replaces Instruction with Due"
    );
    assert_eq!(
        statuses(&mut c),
        vec![("later".into(), InstructionStatus::Accepted)]
    );
    assert_eq!(c.rm.scheduled().len(), 1);
    assert_eq!(c.rm.poll_timeout(), Some(at), "the due time is a deadline");

    // One second early: still waiting.
    c.advance(minutes(15).checked_sub(Duration::from_secs(1)).unwrap());
    assert!(due(&c.take_rm_events()).is_empty());

    c.advance(Duration::from_secs(1));
    let events = c.take_rm_events();
    assert_eq!(due(&events), vec!["later"]);
    let RmEvent::Due(instructed) = events
        .iter()
        .find(|e| matches!(e, RmEvent::Due(_)))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(instructed.explanation.electric_power(), Some(2500.0));
    assert_eq!(
        statuses(&mut c),
        vec![("later".into(), InstructionStatus::Started)]
    );
    assert_eq!(c.rm.scheduled().len(), 0);
    c.assert_no_refusals();
}

#[test]
fn an_instruction_in_the_past_is_due_at_once() {
    let mut c = scheduling(8);
    let at = c.now.checked_sub(minutes(1)).unwrap();
    instruct(&mut c, "now", at);

    assert_eq!(due(&c.take_rm_events()), vec!["now"]);
    assert_eq!(
        statuses(&mut c),
        vec![
            ("now".into(), InstructionStatus::Accepted),
            ("now".into(), InstructionStatus::Started),
        ]
    );
    c.assert_no_refusals();
}

#[test]
fn a_schedule_runs_in_time_order_not_arrival_order() {
    let mut c = scheduling(8);
    let t = |m| c.now.checked_add(minutes(m)).unwrap();
    let (late, early, tie) = (t(30), t(10), t(30));
    instruct(&mut c, "late", late);
    instruct(&mut c, "early", early);
    instruct(&mut c, "tie", tie);
    let _ = c.take_rm_events();

    c.advance(minutes(10));
    assert_eq!(due(&c.take_rm_events()), vec!["early"]);
    c.advance(minutes(20));
    assert_eq!(
        due(&c.take_rm_events()),
        vec!["late", "tie"],
        "same instant: arrival order"
    );
}

#[test]
fn revoking_a_waiting_instruction_answers_revoked() {
    let mut c = scheduling(8);
    let at = c.now.checked_add(minutes(15)).unwrap();
    instruct(&mut c, "doomed", at);
    let _ = statuses(&mut c);

    c.cem
        .revoke(
            RevokableObjects::FrbcInstruction,
            Id::parse("doomed").unwrap(),
            c.now,
        )
        .unwrap();
    c.pump();

    assert_eq!(c.rm.scheduled().len(), 0);
    assert_eq!(
        statuses(&mut c),
        vec![("doomed".into(), InstructionStatus::Revoked)]
    );
    assert!(
        c.take_rm_events()
            .iter()
            .any(|e| matches!(e, RmEvent::Revoked { .. })),
        "the application still hears about it"
    );
    assert_eq!(c.rm.poll_timeout(), None, "nothing left to wake for");
    c.advance(minutes(15));
    assert!(due(&c.take_rm_events()).is_empty());
    c.assert_no_refusals();
}

#[test]
fn a_started_instruction_is_not_revoked_by_the_scheduler() {
    let mut c = scheduling(8);
    let now = c.now;
    instruct(&mut c, "running", now);
    let _ = statuses(&mut c);

    c.cem
        .revoke(
            RevokableObjects::FrbcInstruction,
            Id::parse("running").unwrap(),
            c.now,
        )
        .unwrap();
    c.pump();
    assert!(
        statuses(&mut c).is_empty(),
        "aborting is the application's call"
    );
    assert!(
        c.take_rm_events()
            .iter()
            .any(|e| matches!(e, RmEvent::Revoked { .. }))
    );
}

#[test]
fn a_full_queue_rejects_a_future_instruction_but_not_a_due_one() {
    let mut c = scheduling(1);
    let at = c.now.checked_add(minutes(15)).unwrap();
    instruct(&mut c, "first", at);
    instruct(&mut c, "second", at);
    let now = c.now;
    instruct(&mut c, "immediate", now);

    let events = c.take_rm_events();
    assert!(events.iter().any(|e| matches!(
        e,
        RmEvent::InstructionRejected { id, kind: MessageKind::FrbcInstruction }
            if id.as_str() == "second"
    )));
    assert_eq!(due(&events), vec!["immediate"]);
    assert_eq!(
        statuses(&mut c),
        vec![
            ("first".into(), InstructionStatus::Accepted),
            ("second".into(), InstructionStatus::Rejected),
            ("immediate".into(), InstructionStatus::Accepted),
            ("immediate".into(), InstructionStatus::Started),
        ]
    );
    assert_eq!(c.rm.scheduled().len(), 1);
    c.assert_no_refusals();
}

#[test]
fn deselecting_clears_the_schedule() {
    let mut c = scheduling(8);
    let at = c.now.checked_add(minutes(15)).unwrap();
    instruct(&mut c, "orphan", at);
    let _ = statuses(&mut c);

    c.cem
        .select_control_type(ControlType::NoSelection, c.now)
        .unwrap();
    c.pump();
    assert_eq!(c.rm.scheduled().len(), 0);
    c.advance(minutes(15));
    assert!(due(&c.take_rm_events()).is_empty());
    assert!(statuses(&mut c).is_empty(), "cleared without an answer");
}

#[test]
fn closing_clears_the_schedule() {
    let mut c = scheduling(8);
    let at = c.now.checked_add(minutes(15)).unwrap();
    instruct(&mut c, "orphan", at);

    c.rm.transport_closed(c.now);
    assert_eq!(c.rm.scheduled().len(), 0);
    assert_eq!(c.rm.poll_timeout(), None);
    c.advance(minutes(15));
    assert!(due(&c.take_rm_events()).is_empty());
}

#[test]
fn without_scheduling_instructions_arrive_on_receipt() {
    let mut c = Conversation::battery();
    c.open();
    c.cem
        .select_control_type(ControlType::FillRateBasedControl, c.now)
        .unwrap();
    c.pump();
    c.rm.send(battery_system(c.now), c.now).unwrap();
    c.pump();
    let at = c.now.checked_add(minutes(15)).unwrap();
    instruct(&mut c, "later", at);

    let events = c.take_rm_events();
    assert!(events.iter().any(|e| matches!(e, RmEvent::Instruction(_))));
    assert!(due(&events).is_empty());
    assert!(statuses(&mut c).is_empty(), "the application answers");
    assert_eq!(c.rm.scheduled().len(), 0);
}

#[test]
fn a_refusal_names_the_message_and_the_instruction() {
    let mut c = scheduling(8);
    // An operation mode the description does not have.
    let mut bad = charge("bad", 0.5, c.now);
    bad.message_id = Id::parse("m-bad").unwrap();
    bad.operation_mode = Id::parse("no-such-mode").unwrap();
    let text = s2_kit::codec::encode(&Message::from(bad));
    c.rm.handle_text(&text, c.now);

    let refused = c
        .take_rm_events()
        .into_iter()
        .find_map(|e| match e {
            RmEvent::Refused {
                message_id,
                instruction_id,
                ..
            } => Some((message_id, instruction_id)),
            _ => None,
        })
        .expect("refused");
    assert_eq!(
        refused,
        (
            Some(Id::parse("m-bad").unwrap()),
            Some(Id::parse("bad").unwrap())
        )
    );

    // Too broken to decode: the message_id is still found, the instruction id is not.
    c.rm.handle_text(
        r#"{"message_type":"FRBC.Instruction","message_id":"m-broken","id":3}"#,
        c.now,
    );
    let refused = c
        .take_rm_events()
        .into_iter()
        .find_map(|e| match e {
            RmEvent::Refused {
                message_id,
                instruction_id,
                ..
            } => Some((message_id, instruction_id)),
            _ => None,
        })
        .expect("refused");
    assert_eq!(refused, (Some(Id::parse("m-broken").unwrap()), None));
}
