//! The HTTPS endpoint an S2 Connect node exposes.
//!
//! [`Endpoint`] is the whole of it: which nodes it hosts and which pairings they have come
//! from a [`Store`], which is the part a host implements. [`router`] or [`lan_router`]
//! turns it into an [`axum::Router`], [`websocket_router`] adds the S2 connections, and
//! [`serve`] serves them over TLS.
//!
//! The protocol's rules are in [`proto`](crate::connect::proto); here a request becomes a
//! call, and its result a status code.

mod endpoint;
mod longpoll;
mod routes;
mod store;
mod subnet;
mod tls;
mod ws;

pub use endpoint::{Endpoint, Event, LiveSession};
pub use longpoll::WaitingNode;
pub use routes::{API_VERSIONS, MAX_BODY_BYTES, lan_router, router};
pub use store::{
    Access, DYNAMIC_TOKEN_LIFETIME, Memory, PairedNode, PairingKey, Store, StoreError,
};
pub use subnet::{LocalSubnets, same_subnet};
pub use tls::{Limits, serve, serve_with};
pub use ws::{ServerSocket, websocket_router};
