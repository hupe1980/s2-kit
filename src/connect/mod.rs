//! S2 Connect: discovery, pairing, session initiation and the transport.
//!
//! S2 itself does not specify a transport. **S2 Connect 1.0.0** is the specification for
//! IP: how two nodes find each other, how a person's trust in both becomes a shared
//! secret, and how that secret becomes a WebSocket.
//!
//! ```text
//!  discovery          pairing                    session initiation        S2
//!  ─────────          ───────                    ──────────────────        ──
//!  _s2connect._tcp    requestPairing             initiateSession           wss://
//!  or a typed URL     → challenge/response       → pending accessToken     Authorization:
//!                     requestConnectionDetails   confirmAccessToken          Bearer …
//!                     or postConnectionDetails   → websocketUrl + token
//!                     finalizePairing
//! ```
//!
//! # What lives where
//!
//! [`proto`] is the whole protocol as pure state machines, without sockets, a clock or
//! randomness of its own. The other modules drive it over the network.
//!
//! # Roles
//!
//! The HTTPS client/server roles of pairing are independent of the WebSocket
//! client/server roles of communication, and both are independent of CEM and RM.
//! `S2C §Mapping the CEM and RM to communication server or client`: a WAN node is always
//! the communication server; when both are LAN or both WAN, the CEM is. "A device
//! developed solely for use as an RM in a LAN setup will never function as a
//! communication server."

pub mod proto;

// Gated on `tokio` rather than the `connect-*` features: the WebSocket driver needs the
// same provider and the same `TlsPolicy`, and both `connect-*` imply `tokio`.
#[cfg(feature = "tokio")]
#[cfg_attr(docsrs, doc(cfg(feature = "tokio")))]
pub mod tls;

#[cfg(feature = "connect-client")]
#[cfg_attr(docsrs, doc(cfg(feature = "connect-client")))]
pub mod client;

#[cfg(feature = "connect-server")]
#[cfg_attr(docsrs, doc(cfg(feature = "connect-server")))]
pub mod server;

#[cfg(feature = "discovery")]
#[cfg_attr(docsrs, doc(cfg(feature = "discovery")))]
pub mod discovery;

pub use proto::{
    AccessToken, Backoff, CommunicationServer, CommunicationToken, ConnectError, Deployment,
    EndpointDescription, Fingerprint, NodeDescription, NodeId, NodeIdAlias, Pairing, PairingCode,
    PairingToken, Peer, Role, SessionCredentials, TokenKind,
};
