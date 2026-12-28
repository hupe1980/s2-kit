//! Turning bytes into [`Message`]s, and back.
//!
//! # Two phases, so that every failure can still be answered
//!
//! S2 requires a `ReceptionStatus` that names the message it is about, even for a message
//! that failed to parse. So a [`Peek`] reads `message_type`, `message_id` and
//! `subject_message_id` first, and every error carries what it found.
//! [`DecodeError::reception_status`] turns that into `INVALID_DATA` ("not understood") or
//! `INVALID_MESSAGE` ("not according to schema"), with the nil identifier when there was
//! nothing to name.
//!
//! ```
//! use s2_kit::codec::{decode, DecodeError};
//!
//! let err = decode("{ not json").unwrap_err();
//! let status = err.reception_status();
//! assert_eq!(status.status, s2_kit::types::common::ReceptionStatusValues::InvalidData);
//! assert_eq!(status.subject_message_id, s2_kit::types::Id::NIL);
//! ```
//!
//! # Bounded before it is parsed
//!
//! `maxItems` does not bound a message meaningfully: a schema-legal
//! `PPBC.PowerProfileDefinition` may hold a thousand containers of 288 sequences of 288
//! elements. [`DecodeOptions::max_bytes`] is checked *before* the parser runs.
//!
//! # Where this is more lenient than the schema
//!
//! An explicit `null` on an optional property is read as absent and listed in
//! [`Decoded::nulls`], and a nested object may be written as an array of its values in
//! schema order. Neither can be misread, and re-encoding writes both canonically.

use alloc::borrow::{Cow, ToOwned};
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use serde::Deserialize;
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use crate::message::skip_tag::KeySeed;
use crate::message::{Message, MessageKind};
use crate::schema::Path;
use crate::types::common::{ReceptionStatus, ReceptionStatusValues};
use crate::types::{Id, WireProfile};
use crate::validate::{Report, rules};

/// How much malformation a decoder tolerates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Strictness {
    /// Refuse anything the schema does not define. What an endpoint should do.
    #[default]
    Strict,
    /// Remove properties the schema does not define, report them, and carry on. What a
    /// proxy or an analyzer should do: forwarding a peer's message with an unknown field
    /// stripped is more useful than refusing to look at it.
    Lenient,
}

/// Everything that shapes a decode.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodeOptions {
    /// Strict or lenient.
    pub strictness: Strictness,
    /// The wire profile to decode against.
    pub profile: WireProfile,
    /// The largest message that will be parsed at all.
    pub max_bytes: usize,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self {
            strictness: Strictness::Strict,
            profile: WireProfile::V1_0_0,
            max_bytes: Self::DEFAULT_MAX_BYTES,
        }
    }
}

impl DecodeOptions {
    /// One mebibyte. Large enough for any plausible S2 message, small enough that a peer
    /// cannot exhaust memory with a single legal one.
    pub const DEFAULT_MAX_BYTES: usize = 1024 * 1024;

    /// Decode against a particular wire profile.
    #[must_use]
    pub const fn profile(mut self, profile: WireProfile) -> Self {
        self.profile = profile;
        self
    }

    /// Strip and report unknown properties instead of refusing the message.
    #[must_use]
    pub const fn lenient(mut self) -> Self {
        self.strictness = Strictness::Lenient;
        self
    }

    /// Change the size cap.
    #[must_use]
    pub const fn max_bytes(mut self, bytes: usize) -> Self {
        self.max_bytes = bytes;
        self
    }
}

/// What a decode learned before trying to build a typed message.
///
/// Everything here is optional because everything here can be missing from a message
/// that a peer should not have sent but did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Peek {
    /// The raw `message_type` string, if there was one.
    pub message_type: Option<String>,
    /// The message kind, if this crate knows that type.
    pub kind: Option<MessageKind>,
    /// The `message_id`, if there was one and it was a valid identifier.
    pub message_id: Option<Id>,
    /// The `subject_message_id`, for a `ReceptionStatus`.
    pub subject_message_id: Option<Id>,
}

impl Peek {
    /// The identifier a `ReceptionStatus` about this message should carry.
    ///
    /// The nil identifier when the message had none — which is what the ecosystem does,
    /// and what `[s2-json #21]` is open about.
    #[must_use]
    pub fn subject(&self) -> Id {
        self.usable_id().unwrap_or(Id::NIL)
    }

    /// The message's own identifier. Only a `ReceptionStatus` has none and is named by its
    /// subject; in any other message that property names something else.
    fn usable_id(&self) -> Option<Id> {
        match self.kind {
            Some(MessageKind::ReceptionStatus) => self.message_id.or(self.subject_message_id),
            _ => self.message_id,
        }
    }
}

/// The first usable value of each property, whatever else the object holds: a message with
/// a wrong type or a repeated key is refused, but the refusal should still name it.
#[derive(Default)]
struct RawPeek<'a> {
    message_type: Option<Cow<'a, str>>,
    message_id: Option<Id>,
    subject_message_id: Option<Id>,
}

impl<'de> Deserialize<'de> for RawPeek<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = RawPeek<'de>;
            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawPeek<'de>, A::Error> {
                let mut found = RawPeek::default();
                while let Some(key) = map.next_key_seed(KeySeed)? {
                    let id = |text: Text<'de>| text.0.and_then(|s| Id::parse(&s).ok());
                    match key.as_str() {
                        "message_type" => {
                            let text = map.next_value::<Text<'de>>()?.0;
                            found.message_type = found.message_type.or(text);
                        }
                        "message_id" => {
                            let id = id(map.next_value()?);
                            found.message_id = found.message_id.or(id);
                        }
                        "subject_message_id" => {
                            let id = id(map.next_value()?);
                            found.subject_message_id = found.subject_message_id.or(id);
                        }
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(found)
            }
        }
        deserializer.deserialize_map(Fields)
    }
}

/// A string, or `None` for a value of any other type.
struct Text<'a>(Option<Cow<'a, str>>);

impl<'de> Deserialize<'de> for Text<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AnyValue;
        impl<'de> Visitor<'de> for AnyValue {
            type Value = Text<'de>;
            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("any value")
            }
            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Text<'de>, E> {
                Ok(Text(Some(Cow::Borrowed(v))))
            }
            fn visit_str<E>(self, v: &str) -> Result<Text<'de>, E> {
                Ok(Text(Some(Cow::Owned(v.to_owned()))))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Text<'de>, E> {
                Ok(Text(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Text<'de>, E> {
                Ok(Text(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Text<'de>, E> {
                Ok(Text(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Text<'de>, E> {
                Ok(Text(None))
            }
            fn visit_unit<E>(self) -> Result<Text<'de>, E> {
                Ok(Text(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Text<'de>, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Text(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Text<'de>, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Text(None))
            }
        }
        deserializer.deserialize_any(AnyValue)
    }
}

/// Why a message could not be decoded.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum DecodeError {
    /// Larger than [`DecodeOptions::max_bytes`], and so never parsed.
    #[error("message of {len} bytes exceeds the {max} byte limit")]
    TooLarge {
        /// How big it was.
        len: usize,
        /// How big it was allowed to be.
        max: usize,
    },
    /// Not JSON at all, or not a JSON object.
    #[error("not a JSON object: {reason}")]
    NotJson {
        /// What the parser said.
        reason: String,
    },
    /// No `message_type` property, so there is no way to know what it is.
    #[error("no message_type")]
    NoMessageType {
        /// What the peek found, for the reception status.
        peek: Peek,
    },
    /// A `message_type` this crate does not know.
    #[error("unknown message_type {message_type:?}")]
    UnknownMessageType {
        /// The type that was given.
        message_type: String,
        /// What the peek found.
        peek: Peek,
    },
    /// A message type that does not exist in the negotiated wire profile.
    #[error("{kind} does not exist in S2 JSON {profile}")]
    NotInProfile {
        /// The message.
        kind: MessageKind,
        /// The profile that was being decoded against.
        profile: WireProfile,
        /// What the peek found.
        peek: Peek,
    },
    /// The message does not match the schema: a missing field, a wrong type, an unknown
    /// property in strict mode, or a value outside what the type can hold.
    #[error("{kind} does not match the schema: {reason}")]
    Schema {
        /// Which message it claimed to be.
        kind: MessageKind,
        /// What serde said, which names the offending field.
        reason: String,
        /// What the peek found.
        peek: Peek,
    },
    /// A field the negotiated profile requires is absent, or one it forbids is present.
    #[error("{kind} is not valid in S2 JSON {profile}: {reason}")]
    ProfileMismatch {
        /// Which message.
        kind: MessageKind,
        /// The profile.
        profile: WireProfile,
        /// What is wrong.
        reason: String,
        /// What the peek found.
        peek: Peek,
    },
}

impl DecodeError {
    /// What the peek learned, whatever went wrong afterwards.
    #[must_use]
    pub fn peek(&self) -> Option<&Peek> {
        match self {
            DecodeError::TooLarge { .. } | DecodeError::NotJson { .. } => None,
            DecodeError::NoMessageType { peek }
            | DecodeError::UnknownMessageType { peek, .. }
            | DecodeError::NotInProfile { peek, .. }
            | DecodeError::Schema { peek, .. }
            | DecodeError::ProfileMismatch { peek, .. } => Some(peek),
        }
    }

    /// The reception status the standard prescribes for this failure.
    ///
    /// `S2J schemas/ReceptionStatusValues` draws the line precisely: `INVALID_DATA` is
    /// "Message not understood (e.g. not valid JSON, no message_id found)" and
    /// `INVALID_MESSAGE` is "Message was not according to schema".
    #[must_use]
    pub fn status_value(&self) -> ReceptionStatusValues {
        match self.peek().and_then(Peek::usable_id) {
            Some(_) => ReceptionStatusValues::InvalidMessage,
            None => ReceptionStatusValues::InvalidData,
        }
    }

    /// The complete `ReceptionStatus` to send back.
    #[must_use]
    pub fn reception_status(&self) -> ReceptionStatus {
        ReceptionStatus {
            subject_message_id: self.peek().map_or(Id::NIL, Peek::subject),
            status: self.status_value(),
            diagnostic_label: Some(self.to_string()),
        }
    }
}

/// What a successful decode produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Decoded {
    /// The message.
    pub message: Message,
    /// JSON pointers to the properties the schema does not define, removed in
    /// [`Strictness::Lenient`]. Empty in strict mode, where they are an error.
    pub pruned: Vec<String>,
    /// JSON pointers to optional properties that were `null` rather than absent, up to
    /// [`Report::MAX_VIOLATIONS`] of them.
    pub nulls: Vec<String>,
}

impl Decoded {
    /// What decoding let pass, as warnings: `S2-MSG-005` for each pruned property and
    /// `S2-MSG-009` for each `null`.
    #[must_use]
    pub fn warnings(&self) -> Report {
        let mut out = Report::new();
        for path in &self.pruned {
            out.push(
                rules::UNKNOWN_PROPERTY,
                path,
                "the schema defines no such property, so it was removed",
            );
        }
        for path in &self.nulls {
            out.push(
                rules::EXPLICIT_NULL,
                path,
                "the schema allows no null here; leave the property out",
            );
        }
        out
    }
}

/// Decode one S2 message, strictly, against S2 JSON v1.0.0.
pub fn decode(text: &str) -> Result<Message, DecodeError> {
    decode_with(text, &DecodeOptions::default()).map(|d| d.message)
}

/// Decode one S2 message.
pub fn decode_with(text: &str, options: &DecodeOptions) -> Result<Decoded, DecodeError> {
    if text.len() > options.max_bytes {
        return Err(DecodeError::TooLarge {
            len: text.len(),
            max: options.max_bytes,
        });
    }

    // Nearly every message is a good one with its `message_type` first, and then a single
    // pass is enough. Whatever is wrong is found again, and named, by the full path.
    if options.strictness == Strictness::Strict
        && let Some(kind) = leading_kind(text)
        && kind.exists_in(options.profile)
        && let Ok(message) = Message::decode_as(kind, text)
        && profile_mismatch(&message, options.profile).is_none()
    {
        return Ok(Decoded {
            message,
            pruned: Vec::new(),
            nulls: nulls(text),
        });
    }

    let peek = peek(text)?;
    let Some(message_type) = peek.message_type.clone() else {
        return Err(DecodeError::NoMessageType { peek });
    };
    let Some(kind) = peek.kind else {
        return Err(DecodeError::UnknownMessageType { message_type, peek });
    };
    if !kind.exists_in(options.profile) {
        return Err(DecodeError::NotInProfile {
            kind,
            profile: options.profile,
            peek,
        });
    }

    // The peek read the whole text, so what fails from here on is JSON.
    let schema = |e: serde_json::Error| DecodeError::Schema {
        kind,
        reason: e.to_string(),
        peek: peek.clone(),
    };
    let mut pruned = Vec::new();
    let (message, nulls) = match options.strictness {
        Strictness::Strict => (Message::decode_as(kind, text).map_err(schema)?, nulls(text)),
        Strictness::Lenient => {
            let mut value = serde_json::from_str::<Value>(text).map_err(schema)?;
            crate::schema::prune_unknown(&mut value, kind.as_str(), options.profile, &mut pruned);
            if let Some(object) = value.as_object_mut() {
                object.remove("message_type");
            }
            let nulls = null_paths(&value);
            (Message::from_payload(kind, value).map_err(schema)?, nulls)
        }
    };

    if let Some(reason) = profile_mismatch(&message, options.profile) {
        return Err(DecodeError::ProfileMismatch {
            kind,
            profile: options.profile,
            reason: reason.to_owned(),
            peek,
        });
    }
    Ok(Decoded {
        message,
        pruned,
        nulls,
    })
}

/// The kind of a message whose first property is its `message_type`, with no escapes.
fn leading_kind(text: &str) -> Option<MessageKind> {
    let rest = text.trim_ascii_start().strip_prefix('{')?;
    let rest = rest.trim_ascii_start().strip_prefix("\"message_type\"")?;
    let rest = rest.trim_ascii_start().strip_prefix(':')?;
    let rest = rest.trim_ascii_start().strip_prefix('"')?;
    MessageKind::from_wire(rest.split_once('"')?.0)
}

/// The nulls in a text that decoded. Looked for only when the word occurs at all, so a
/// clean message pays for one scan.
fn nulls(text: &str) -> Vec<String> {
    if !text.contains("null") {
        return Vec::new();
    }
    serde_json::from_str(text).map_or_else(|_| Vec::new(), |value| null_paths(&value))
}

/// JSON pointers to every `null` in `value`, up to as many as a report can hold.
fn null_paths(value: &Value) -> Vec<String> {
    fn walk(value: &Value, path: Path<'_>, out: &mut Vec<String>) {
        if out.len() >= Report::MAX_VIOLATIONS {
            return;
        }
        match value {
            Value::Null => out.push(path.to_string()),
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    walk(item, path.index(i), out);
                }
            }
            Value::Object(fields) => {
                for (name, field) in fields {
                    walk(field, path.child(name), out);
                }
            }
            Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }
    let mut out = Vec::new();
    walk(value, Path::Root, &mut out);
    out
}

/// Read the three fields a reception status needs, tolerating everything else.
pub fn peek(text: &str) -> Result<Peek, DecodeError> {
    let raw: RawPeek = serde_json::from_str(text).map_err(|e| DecodeError::NotJson {
        reason: e.to_string(),
    })?;
    Ok(Peek {
        kind: raw.message_type.as_deref().and_then(MessageKind::from_wire),
        message_type: raw.message_type.map(Cow::into_owned),
        message_id: raw.message_id,
        subject_message_id: raw.subject_message_id,
    })
}

/// What is wrong with the message in this profile: the one place the two differ.
fn profile_mismatch(message: &Message, profile: WireProfile) -> Option<&'static str> {
    let Message::DdbcSystemDescription(d) = message else {
        return None;
    };
    let required = profile.ddbc_system_description_carries_demand_rate();
    match (required, d.present_demand_rate.is_some()) {
        (true, false) => Some("present_demand_rate is required in v0.0.2-beta"),
        (false, true) => {
            Some("present_demand_rate was removed in v1.0.0; send DDBC.PresentDemandStatus instead")
        }
        _ => None,
    }
}

/// Why a message could not be encoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EncodeError {
    /// A NaN or an infinity, which JSON cannot carry.
    #[error("the number at {path} is not finite, and JSON cannot carry it")]
    NonFinite {
        /// A JSON pointer to it.
        path: String,
    },
    /// A value with no wire form, such as an instant outside the years 0 to 9999.
    #[error("{reason}")]
    Unrepresentable {
        /// What the serializer said.
        reason: String,
    },
}

/// Encode one S2 message.
///
/// The output is canonical: properties in schema order, absent optionals omitted,
/// timestamps in UTC with as few fractional digits as lose nothing.
pub fn encode(message: &Message) -> Result<String, EncodeError> {
    let text = serde_json::to_string(message).map_err(|e| EncodeError::Unrepresentable {
        reason: e.to_string(),
    })?;
    // serde_json writes a number JSON cannot carry as `null`, and nothing else here is
    // ever null.
    match nulls(&text).into_iter().next() {
        Some(path) => Err(EncodeError::NonFinite { path }),
        None => Ok(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Timestamp;

    const STORAGE_STATUS: &str =
        r#"{"message_type":"FRBC.StorageStatus","message_id":"m1","present_fill_level":52.0}"#;

    #[test]
    fn a_good_message_decodes() {
        let m = decode(STORAGE_STATUS).unwrap();
        assert_eq!(m.kind(), MessageKind::FrbcStorageStatus);
        assert_eq!(m.id(), Some(Id::new_const("m1")));
    }

    #[test]
    fn encoding_is_canonical_and_round_trips() {
        let m = decode(STORAGE_STATUS).unwrap();
        assert_eq!(encode(&m).unwrap(), STORAGE_STATUS);
    }

    #[test]
    fn broken_json_is_invalid_data_naming_nothing() {
        let e = decode("{ not json").unwrap_err();
        assert_eq!(e.status_value(), ReceptionStatusValues::InvalidData);
        assert_eq!(e.reception_status().subject_message_id, Id::NIL);
    }

    #[test]
    fn a_schema_violation_is_invalid_message_naming_the_right_id() {
        // Right type, missing a required field.
        let e = decode(r#"{"message_type":"FRBC.StorageStatus","message_id":"m1"}"#).unwrap_err();
        assert_eq!(e.status_value(), ReceptionStatusValues::InvalidMessage);
        let status = e.reception_status();
        assert_eq!(status.subject_message_id, Id::new_const("m1"));
        assert!(
            status
                .diagnostic_label
                .unwrap()
                .contains("present_fill_level")
        );
    }

    #[test]
    fn an_unknown_property_is_refused_in_strict_mode_and_pruned_in_lenient() {
        let text = r#"{"message_type":"FRBC.StorageStatus","message_id":"m1","present_fill_level":52.0,"vendor":1}"#;
        assert!(decode(text).is_err());

        let decoded = decode_with(text, &DecodeOptions::default().lenient()).unwrap();
        assert_eq!(decoded.pruned, alloc::vec!["/vendor".to_string()]);
        assert_eq!(decoded.message.kind(), MessageKind::FrbcStorageStatus);
    }

    #[test]
    fn no_message_type_is_reported_with_whatever_id_was_there() {
        let e = decode(r#"{"message_id":"m1","present_fill_level":1.0}"#).unwrap_err();
        // There was an id, so the peer can be told which message failed; the status is
        // INVALID_MESSAGE rather than INVALID_DATA because we could name it.
        assert_eq!(e.status_value(), ReceptionStatusValues::InvalidMessage);
        assert_eq!(e.reception_status().subject_message_id, Id::new_const("m1"));

        // With nothing to name, it is INVALID_DATA and the nil identifier.
        let e = decode(r#"{"present_fill_level":1.0}"#).unwrap_err();
        assert_eq!(e.status_value(), ReceptionStatusValues::InvalidData);
        assert_eq!(e.reception_status().subject_message_id, Id::NIL);
    }

    #[test]
    fn a_message_type_written_with_json_escapes_still_decodes() {
        // `\u002E` is a dot. JSON says these two documents carry the same string, and a
        // peer is entitled to emit either — some JSON writers escape aggressively. A
        // peek that borrowed the slice would answer "expected a borrowed string" and
        // turn a perfectly good status into INVALID_DATA naming nothing.
        let escaped = "{\"message_type\":\"FRBC\\u002EStorageStatus\",\
                       \"message_id\":\"m1\",\"present_fill_level\":52.0}";
        let peeked = peek(escaped).unwrap();
        assert_eq!(peeked.kind, Some(MessageKind::FrbcStorageStatus));
        assert_eq!(peeked.message_type.as_deref(), Some("FRBC.StorageStatus"));
        assert_eq!(peeked.message_id, Some(Id::new_const("m1")));

        let message = decode(escaped).unwrap();
        assert_eq!(message.kind(), MessageKind::FrbcStorageStatus);
        // And it re-encodes canonically, which is the unescaped spelling.
        assert_eq!(encode(&message).unwrap(), STORAGE_STATUS);
    }

    #[test]
    fn an_unparseable_message_id_is_treated_as_no_id() {
        // `a b` cannot be an S2 identifier, so it cannot be echoed in a reception status.
        let e = decode(r#"{"message_type":"FRBC.StorageStatus","message_id":"a b"}"#).unwrap_err();
        assert_eq!(e.reception_status().subject_message_id, Id::NIL);
    }

    #[test]
    fn an_unknown_message_type_is_named_in_the_diagnostic() {
        let e = decode(r#"{"message_type":"FRBC.Surprise","message_id":"m1"}"#).unwrap_err();
        assert!(matches!(e, DecodeError::UnknownMessageType { .. }));
        assert!(e.to_string().contains("FRBC.Surprise"));
        assert_eq!(e.reception_status().subject_message_id, Id::new_const("m1"));
    }

    #[test]
    fn a_message_larger_than_the_cap_is_never_parsed() {
        let big = alloc::format!(
            r#"{{"message_type":"FRBC.StorageStatus","message_id":"m1","present_fill_level":{}}}"#,
            "1".repeat(2000)
        );
        let options = DecodeOptions::default().max_bytes(512);
        let e = decode_with(&big, &options).unwrap_err();
        assert!(matches!(e, DecodeError::TooLarge { .. }));
        assert_eq!(e.status_value(), ReceptionStatusValues::InvalidData);
    }

    #[test]
    fn the_ddbc_difference_between_the_two_profiles_is_enforced() {
        let beta = r#"{"message_type":"DDBC.SystemDescription","message_id":"m1",
            "valid_from":"2019-08-24T14:15:22Z","actuators":[],
            "present_demand_rate":{"start_of_range":0.0,"end_of_range":1.0},
            "provides_average_demand_rate_forecast":false}"#;
        let one_zero = r#"{"message_type":"DDBC.SystemDescription","message_id":"m1",
            "valid_from":"2019-08-24T14:15:22Z","actuators":[],
            "provides_average_demand_rate_forecast":false}"#;

        // Each is right in its own profile...
        assert!(
            decode_with(
                one_zero,
                &DecodeOptions::default().profile(WireProfile::V1_0_0)
            )
            .is_ok()
        );
        assert!(
            decode_with(
                beta,
                &DecodeOptions::default().profile(WireProfile::V0_0_2Beta)
            )
            .is_ok()
        );
        // ...and wrong in the other.
        let e =
            decode_with(beta, &DecodeOptions::default().profile(WireProfile::V1_0_0)).unwrap_err();
        assert!(matches!(e, DecodeError::ProfileMismatch { .. }), "{e}");
        let e = decode_with(
            one_zero,
            &DecodeOptions::default().profile(WireProfile::V0_0_2Beta),
        )
        .unwrap_err();
        assert!(matches!(e, DecodeError::ProfileMismatch { .. }), "{e}");
    }

    #[test]
    fn a_lenient_reader_on_the_beta_profile_still_reads_the_beta_shape() {
        // The bug this pins: lenient pruning ran against the v1.0.0 property table, so
        // it stripped `present_demand_rate` — which `0.0.2-beta` *requires* — and then
        // `check_profile` refused the message for the field the pruner had just removed.
        // An `Analyzer` on the beta profile could therefore not read a single conforming
        // `DDBC.SystemDescription`, which is precisely the transcript it exists for.
        let beta = r#"{"message_type":"DDBC.SystemDescription","message_id":"m1",
            "valid_from":"2019-08-24T14:15:22Z","actuators":[],
            "present_demand_rate":{"start_of_range":0.0,"end_of_range":1.0},
            "provides_average_demand_rate_forecast":false,"vendor":"x"}"#;
        let options = DecodeOptions::default()
            .profile(WireProfile::V0_0_2Beta)
            .lenient();
        let decoded = decode_with(beta, &options).expect("a conforming beta message");
        assert_eq!(decoded.pruned, alloc::vec!["/vendor".to_string()]);
        let Message::DdbcSystemDescription(d) = decoded.message else {
            panic!("wrong kind")
        };
        assert!(d.present_demand_rate.is_some());
    }

    #[test]
    fn the_message_new_in_one_zero_is_refused_in_the_beta_profile() {
        let text = r#"{"message_type":"DDBC.PresentDemandStatus","message_id":"m1",
            "present_demand_rate":{"start_of_range":0.0,"end_of_range":1.0}}"#;
        assert!(decode(text).is_ok());
        let e = decode_with(
            text,
            &DecodeOptions::default().profile(WireProfile::V0_0_2Beta),
        )
        .unwrap_err();
        assert!(matches!(e, DecodeError::NotInProfile { .. }), "{e}");
    }

    #[test]
    fn a_reception_status_is_never_answered_but_still_peeks() {
        let text = r#"{"message_type":"ReceptionStatus","subject_message_id":"m1","status":"OK"}"#;
        let p = peek(text).unwrap();
        assert_eq!(p.subject_message_id, Some(Id::new_const("m1")));
        assert_eq!(p.message_id, None);
        assert_eq!(p.subject(), Id::new_const("m1"));
        let m = decode(text).unwrap();
        assert_eq!(m.kind(), MessageKind::ReceptionStatus);
    }

    #[test]
    fn timestamps_survive_a_round_trip_unchanged() {
        let text = r#"{"message_type":"PowerMeasurement","message_id":"m1","measurement_timestamp":"2019-08-24T14:15:22Z","values":[{"commodity_quantity":"ELECTRIC.POWER.L1","value":510.6}]}"#;
        let m = decode(text).unwrap();
        assert_eq!(encode(&m).unwrap(), text);
        let _ = Timestamp::UNIX_EPOCH;
    }

    #[test]
    fn what_json_cannot_carry_is_an_error_and_not_a_null() {
        let m: Message = crate::types::frbc::StorageStatus {
            message_id: Id::new_const("m1"),
            present_fill_level: f64::NAN,
        }
        .into();
        let error = encode(&m).unwrap_err();
        assert!(error.to_string().contains("/present_fill_level"), "{error}");
    }

    #[test]
    fn a_label_that_looks_like_a_null_is_a_label() {
        let text = r#"{"message_type":"SessionRequest","message_id":"m1","request":"TERMINATE","diagnostic_label":"x:null"}"#;
        assert_eq!(encode(&decode(text).unwrap()).unwrap(), text);
    }

    #[test]
    fn an_explicit_null_is_read_as_absent_and_reported() {
        let text = r#"{"message_type":"FRBC.ActuatorStatus","message_id":"m1","actuator_id":"a1","active_operation_mode_id":"om1","operation_mode_factor":0.5,"previous_operation_mode_id":null}"#;
        for options in [DecodeOptions::default(), DecodeOptions::default().lenient()] {
            let decoded = decode_with(text, &options).unwrap();
            assert_eq!(decoded.nulls, ["/previous_operation_mode_id"]);
            let report = decoded.warnings();
            assert!(report.contains(rules::EXPLICIT_NULL) && !report.has_errors());
        }
        // On a required property it is a wrong type, as before.
        assert!(decode(&STORAGE_STATUS.replace("52.0", "null")).is_err());
        assert!(
            decode_with(STORAGE_STATUS, &DecodeOptions::default())
                .unwrap()
                .nulls
                .is_empty()
        );
    }
}
