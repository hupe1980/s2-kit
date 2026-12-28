//! SHA-256 certificate fingerprints.

use alloc::string::String;

use serde::{Deserialize, Serialize};

use super::{ConnectError, HmacBinding};

/// A SHA-256 certificate fingerprint: the 32 bytes, not the string.
///
/// `S2C §Challenge response process`: fingerprints "must be decoded as hexadecimal string
/// before it can be used as input". Written, and serialized, as plain lowercase
/// hexadecimal; read in either case, with or without colons.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    /// The fingerprint of a DER-encoded certificate.
    #[must_use]
    pub fn of(der: impl AsRef<[u8]>) -> Self {
        use sha2::Digest as _;
        Self(sha2::Sha256::digest(der.as_ref()).into())
    }

    /// Parse one written as hexadecimal, with or without colons.
    pub fn parse(hex: &str) -> Result<Self, ConnectError> {
        let mut digits = hex.bytes().filter(|b| *b != b':' && *b != b' ').map(|b| {
            char::from(b)
                .to_digit(16)
                .and_then(|d| u8::try_from(d).ok())
        });
        let mut bytes = [0u8; 32];
        for byte in &mut bytes {
            let (Some(Some(high)), Some(Some(low))) = (digits.next(), digits.next()) else {
                return Err(ConnectError::MalformedFingerprint);
            };
            *byte = high << 4 | low;
        }
        match digits.next() {
            None => Ok(Self(bytes)),
            Some(_) => Err(ConnectError::MalformedFingerprint),
        }
    }

    /// A fingerprint from its 32 bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Lowercase hexadecimal with no separators: the form that goes on the wire.
    #[must_use]
    pub fn to_hex(&self) -> String {
        alloc::format!("{self}")
    }

    /// The HMAC binding of a LAN pairing server that serves this leaf certificate.
    #[must_use]
    pub const fn binding(self) -> HmacBinding {
        HmacBinding::LeafFingerprint(self)
    }
}

impl core::fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl core::fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

impl Serialize for Fingerprint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Fingerprint {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let hex = String::deserialize(deserializer)?;
        Self::parse(&hex).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString as _;

    #[test]
    fn a_fingerprint_is_read_however_a_tool_printed_it() {
        let colons = "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:\
                      AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99";
        let plain = colons.replace(':', "").to_lowercase();
        let fingerprint = Fingerprint::parse(colons).unwrap();
        assert_eq!(fingerprint, Fingerprint::parse(&plain).unwrap());
        assert_eq!(fingerprint.to_hex(), plain);
        let json = serde_json::to_string(&fingerprint).unwrap();
        assert_eq!(json, alloc::format!("\"{plain}\""));
        assert_eq!(
            serde_json::from_str::<Fingerprint>(&json).unwrap(),
            fingerprint
        );
    }

    #[test]
    fn something_that_is_not_a_fingerprint_is_refused() {
        for text in [
            "",
            "AA:BB",
            "nonsense",
            &"zz".repeat(32),
            &"ab".repeat(33),
            &"a".repeat(63),
        ] {
            assert!(Fingerprint::parse(text).is_err(), "{}", text.to_string());
        }
    }
}
