//! The HTTPS client of S2 Connect: [`Pairing`] with a peer, then a [`Session`] with it as
//! often as needed. [`LanClient`] is for what comes before pairing.
//!
//! The protocol's rules are in [`proto`](super::proto); this carries its requests. The one
//! thing it adds is the order in a LAN: the certificate the challenge response is bound to
//! is the one the first request met.

mod http;
mod lan;
mod pairing;
mod session;

pub use http::{BoxError, Error, MAX_RESPONSE_BYTES, Status};
pub use lan::LanClient;
pub use pairing::Pairing;
pub use session::Session;
