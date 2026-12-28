//! The S2 WebSocket: the route that checks the communication token, and the transport.

use alloc::string::ToString;
use alloc::sync::Arc;
use core::future::Future;
use core::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::SinkExt as _;

use crate::io::{Error, Received, TextTransport};

use super::endpoint::{Endpoint, LiveSession};
use super::store::PairingKey;

/// How long a peer may take to accept the close frame of a connection that must end.
const GOODBYE: Duration = Duration::from_secs(1);

/// A WebSocket a paired peer opened, for an [`io::Driver`](crate::io::Driver).
///
/// It closes, and reads as closed, when the pairing ends.
#[derive(Debug)]
pub struct ServerSocket {
    socket: WebSocket,
    session: LiveSession,
}

impl ServerSocket {
    /// Wrap the upgraded socket of a connection the endpoint accepted.
    #[must_use]
    pub fn new(socket: WebSocket, session: LiveSession) -> Self {
        Self { socket, session }
    }

    async fn feed(&mut self, message: WsMessage) -> Result<(), Error> {
        tokio::select! {
            fed = self.socket.feed(message) => fed.map_err(|e| Error::Transport(e.to_string())),
            () = self.session.ended() => Err(pairing_ended()),
        }
    }
}

fn pairing_ended() -> Error {
    Error::Transport("the pairing has ended".to_string())
}

impl TextTransport for ServerSocket {
    async fn send_text(&mut self, text: &str) -> Result<(), Error> {
        self.feed(WsMessage::Text(text.into())).await
    }

    async fn ping(&mut self) -> Result<(), Error> {
        self.feed(WsMessage::Ping(axum::body::Bytes::new())).await
    }

    async fn flush(&mut self) -> Result<(), Error> {
        tokio::select! {
            sent = self.socket.flush() => sent.map_err(|e| Error::Transport(e.to_string())),
            () = self.session.ended() => Err(pairing_ended()),
        }
    }

    async fn recv(&mut self) -> Result<Option<Received>, Error> {
        let frame = tokio::select! {
            frame = self.socket.recv() => frame,
            () = self.session.ended() => {
                self.close().await;
                return Ok(None);
            }
        };
        match frame {
            None | Some(Ok(WsMessage::Close(_))) => Ok(None),
            Some(Err(e)) => Err(Error::Transport(e.to_string())),
            Some(Ok(WsMessage::Text(text))) => Ok(Some(Received::Text(text.to_string()))),
            // axum answers pings itself; either proves the peer is there.
            Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_))) => Ok(Some(Received::Alive)),
            Some(Ok(WsMessage::Binary(_))) => Err(Error::UnexpectedFrame("binary".to_string())),
        }
    }

    async fn close(&mut self) {
        let _ = tokio::time::timeout(GOODBYE, self.socket.send(WsMessage::Close(None))).await;
    }
}

struct WsState<H> {
    endpoint: Arc<Endpoint>,
    handler: Arc<H>,
}

// Not derived, which would ask for `H: Clone`.
impl<H> Clone for WsState<H> {
    fn clone(&self) -> Self {
        Self {
            endpoint: self.endpoint.clone(),
            handler: self.handler.clone(),
        }
    }
}

/// A router serving the S2 WebSocket at `path`, for clients with a communication token.
///
/// `on_session` runs for each connection, with the pairing it belongs to, and the
/// connection is closed when it returns. A token that is missing, unknown, expired or used
/// before is a `401`. When the pairing ends the connection does too, and the handler is
/// dropped if it has not returned two seconds later.
///
/// Merge it with [`router`](super::router) or [`lan_router`](super::lan_router).
///
/// ```no_run
/// # use std::sync::Arc;
/// use s2_kit::connect::server::{Endpoint, websocket_router};
/// use s2_kit::io::Driver;
/// use s2_kit::prelude::*;
///
/// # fn build(endpoint: Arc<Endpoint>) -> axum::Router {
/// websocket_router(endpoint, "/s2", |pairing, socket| async move {
///     // `pairing.remote` is the peer; `pairing.local` is which of our nodes it is for.
///     let mut cem = CemSession::new(CemConfig::default().pre_negotiated(WireProfile::V1_0_0));
///     cem.open(Timestamp::now());
///     let _ = Driver::new(socket).run(&mut cem, |_event, _session| {}).await;
///     let _ = pairing;
/// })
/// # }
/// ```
pub fn websocket_router<H, Fut>(endpoint: Arc<Endpoint>, path: &str, on_session: H) -> axum::Router
where
    H: Fn(PairingKey, ServerSocket) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    axum::Router::new()
        .route(path, get(upgrade::<H, Fut>))
        .with_state(WsState {
            endpoint,
            handler: Arc::new(on_session),
        })
}

async fn upgrade<H, Fut>(
    State(state): State<WsState<H>>,
    super::routes::Bearer(bearer): super::routes::Bearer,
    upgrade: WebSocketUpgrade,
) -> Response
where
    H: Fn(PairingKey, ServerSocket) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let Some(session) = state.endpoint.accept_connection(&bearer) else {
        crate::trace::event!(warn, "refused a WebSocket with an unusable token");
        return StatusCode::UNAUTHORIZED.into_response();
    };
    crate::trace::event!(info, node = %session.key().remote, "accepted an S2 WebSocket");
    // Here and not only in the codec, which sees a message once it is buffered.
    let limit = state.endpoint.max_message_bytes;
    upgrade
        .max_message_size(limit)
        .max_frame_size(limit)
        .on_upgrade(move |socket| async move {
            let ended = session.ended();
            let key = session.key();
            tokio::select! {
                () = (state.handler)(key, ServerSocket::new(socket, session)) => {}
                () = async { ended.await; tokio::time::sleep(2 * GOODBYE).await } => {}
            }
        })
}
