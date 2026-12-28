#![no_main]
//! The validator must terminate and never panic, on any message the decoder accepted.
//!
//! It walks arrays the peer sized, indexes by factors the peer chose and interpolates
//! between values the peer supplied — all of which are places an arithmetic panic hides.

use libfuzzer_sys::fuzz_target;
use s2_kit::codec;
use s2_kit::types::common::ReceptionStatusValues;
use s2_kit::validate::{Context, Report, Validate};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = core::str::from_utf8(data) else {
        return;
    };
    let Ok(message) = codec::decode(text) else {
        return;
    };

    // Once knowing nothing, and once knowing that nothing has been published.
    let nothing_published = Context {
        pebc_constraints: Some(&[]),
        ppbc_profiles: Some(&[]),
        instructions: Some(&[]),
        published: Some(&[]),
        now: Some(s2_kit::types::Timestamp::UNIX_EPOCH),
        ..Context::empty()
    };
    let _ = message.validate(&nothing_published);
    let report = message.validate(&Context::empty());
    assert!(report.violations().len() <= Report::MAX_VIOLATIONS);
    if report.has_errors() {
        assert_ne!(report.reception_status(), ReceptionStatusValues::Ok);
    } else {
        assert_eq!(report.reception_status(), ReceptionStatusValues::Ok);
    }

    // And the explanation must not panic on anything the validator accepted.
    let _ = s2_kit::model::explain(&message, &Context::empty());
});
