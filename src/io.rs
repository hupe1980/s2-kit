//! Driving a session over a real transport.
//!
//! [`Driver`] flushes what a session wants to send, waits for a frame, the session's own
//! deadline or a keep-alive ping, and feeds back what arrives. All decisions are made in
//! [`crate::session`].
//!
//! [`WebSocket`] is the transport S2 Connect specifies. S2 itself is transport-agnostic, so
//! anything else that carries text can implement [`TextTransport`].
//!
//! ```no_run
//! use s2_kit::prelude::*;
//! use s2_kit::io::{Driver, WebSocket};
//!
//! # async fn run(
//! #     details: ResourceManagerDetails,
//! #     mut readings: tokio::sync::mpsc::Receiver<PowerMeasurement>,
//! # ) -> Result<(), Box<dyn std::error::Error>> {
//! let mut rm = RmSession::new(RmConfig::default(), details);
//! let socket = WebSocket::connect("wss://cem.local/s2", Some("token")).await?;
//! let mut driver = Driver::new(socket);
//!
//! loop {
//!     // `step` may be dropped at any point, so the application can wait on its own work
//!     // beside it.
//!     tokio::select! {
//!         () = driver.step(&mut rm) => {}
//!         Some(reading) = readings.recv() => {
//!             if let Err(e) = rm.send(reading, Timestamp::now()) {
//!                 eprintln!("not sent: {e}");
//!             }
//!         }
//!     }
//!     while let Some(event) = rm.poll_event() {
//!         match event {
//!             RmEvent::Ready { control_type } => { /* send a description */ }
//!             RmEvent::Instruction(i) => { /* i.explanation says what to do */ }
//!             // However the connection ended, this is where it is heard.
//!             RmEvent::Closed { reason, .. } => return Err(reason.into()),
//!             _ => {}
//!         }
//!     }
//! }
//! # }
//! ```

use alloc::string::{String, ToString};
use core::future::Future;

use futures_util::{SinkExt, StreamExt};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Message as WsMessage;

use crate::session::{CloseReason, Role, Session, SessionState};
use crate::types::{Duration, Timestamp};

/// S2 Connect's keep-alive interval.
///
/// `S2C §Keepalive & heartbeat`: "S2 WebSockets implementations **should** send a ping
/// frame every 30 seconds, and **must not** wait more than 60 seconds between sending
/// ping frames."
pub const PING_INTERVAL: Duration = Duration::from_secs(30);

/// How long the transport may take to accept what is written to it, or to close.
///
/// A peer that stops reading fills the buffers in between, and a write then waits for
/// ever. The driver ends the session instead.
pub const WRITE_LIMIT: Duration = Duration::from_secs(20);

/// How long a dial may take: name resolution, TCP, TLS and the WebSocket upgrade.
pub const DIAL_LIMIT: Duration = Duration::from_secs(30);

/// Something went wrong at the transport.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The transport failed.
    #[error("transport error: {0}")]
    Transport(String),
    /// A frame arrived that is not S2: a binary frame, for instance.
    #[error("unexpected frame: {0}")]
    UnexpectedFrame(String),
    /// Something took longer than it may.
    #[error("{0} took too long")]
    TimedOut(&'static str),
}

/// A two-way channel that carries S2 messages as text.
///
/// # Every method but `close` must be cancel-safe
///
/// [`Driver::step`] waits for a frame and a timer at once, and an application may drop the
/// whole step to do something else. Whatever future is dropped must have done either all
/// of its work or none:
///
/// - [`recv`](Self::recv) must not hold a frame it has taken from its source across an
///   `await`. A single `next()` on a stream is safe; an implementation that reassembles
///   or decompresses keeps that state in `self`.
/// - [`send_text`](Self::send_text) and [`ping`](Self::ping) must hand the frame over in
///   one go, as `SinkExt::feed` does, and leave pushing it out to
///   [`flush`](Self::flush). One that was dropped is called again with the same text.
pub trait TextTransport {
    /// Hand one message over, waiting for room if there is none.
    fn send_text(&mut self, text: &str) -> impl Future<Output = Result<(), Error>> + Send;
    /// Hand a keep-alive over, if the transport has one.
    fn ping(&mut self) -> impl Future<Output = Result<(), Error>> + Send;
    /// Push out everything handed over.
    fn flush(&mut self) -> impl Future<Output = Result<(), Error>> + Send;
    /// Wait for one frame. `None` when the peer closed.
    ///
    /// Report frames that only prove the peer is there, a ping or a pong, as
    /// [`Received::Alive`]: the driver's idle limit counts them, so that a quiet link is
    /// not taken for a dead one.
    fn recv(&mut self) -> impl Future<Output = Result<Option<Received>, Error>> + Send;
    /// Close.
    fn close(&mut self) -> impl Future<Output = ()> + Send;
}

/// One thing a [`TextTransport`] received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Received {
    /// An S2 message.
    Text(String),
    /// A frame that carries nothing but proof the peer is there: a ping or a pong.
    Alive,
}

/// How long a connection may go without a single frame from the peer — not a message, not
/// a pong — before the driver treats it as gone.
///
/// A half-open TCP connection (a router rebooted, a cable pulled) sends nothing and
/// reports nothing; without a limit the driver pings into it for ever and reconnection,
/// which `S2C §Reconnection strategy` says the client "**must**" attempt, never starts.
/// Three [`PING_INTERVAL`]s, so one lost pong is not enough.
pub const IDLE_LIMIT: Duration = Duration::from_secs(90);

/// A WebSocket, as S2 Connect specifies it.
pub struct WebSocket<S> {
    stream: tokio_tungstenite::WebSocketStream<S>,
}

/// The socket [`WebSocket::connect`] returns.
///
/// Long-hand it is `WebSocket<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>`:
/// three foreign names a struct that stores a driver would otherwise have to write down.
/// [`tokio_tungstenite`] is re-exported at the crate root for what this alias does not
/// cover.
///
/// ```no_run
/// struct Gateway {
///     socket: s2_kit::io::Dialled,
/// }
/// # async fn run() -> Result<(), s2_kit::io::Error> {
/// let gateway = Gateway { socket: s2_kit::io::WebSocket::connect("wss://hub.local/s2", None).await? };
/// # let _ = gateway;
/// # Ok(())
/// # }
/// ```
pub type Dialled = WebSocket<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// How to open a [`WebSocket`].
///
/// The WebSocket library buffers a whole frame before this crate sees it, so the size cap
/// has to be set here as well as in [`codec`](crate::codec). Both default to
/// [`DecodeOptions::DEFAULT_MAX_BYTES`](crate::codec::DecodeOptions::DEFAULT_MAX_BYTES), one
/// mebibyte. Raise both together or neither.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct WebSocketOptions<'a> {
    /// The bearer token, which under S2 Connect is the `websocketToken`.
    pub bearer: Option<&'a str>,
    /// The largest frame the transport will buffer. `None` is the codec's own default.
    pub max_message_bytes: Option<usize>,
    /// How to authenticate the server's certificate. `None` is
    /// [`TlsPolicy::Web`](crate::connect::tls::TlsPolicy::Web), the public PKI.
    pub policy: Option<&'a crate::connect::tls::TlsPolicy>,
    /// Send the bearer over plaintext `ws://`. Off: a bearer is an S2 Connect
    /// communication token, and `S2C §Encrypted connection` says "S2 **MUST NOT** be sent
    /// over unencrypted channels". A bare-WebSocket peer with no bearer is unaffected.
    pub allow_insecure_bearer: bool,
}

impl<'a> WebSocketOptions<'a> {
    /// Permit a bearer over `ws://` — for a loopback test and nothing else.
    #[must_use]
    pub const fn allow_insecure_bearer(mut self) -> Self {
        self.allow_insecure_bearer = true;
        self
    }

    /// With this bearer token.
    #[must_use]
    pub const fn bearer(mut self, bearer: &'a str) -> Self {
        self.bearer = Some(bearer);
        self
    }

    /// Buffer no frame larger than this.
    #[must_use]
    pub const fn max_message_bytes(mut self, bytes: usize) -> Self {
        self.max_message_bytes = Some(bytes);
        self
    }

    /// Authenticate the server under this TLS policy.
    #[must_use]
    pub const fn policy(mut self, policy: &'a crate::connect::tls::TlsPolicy) -> Self {
        self.policy = Some(policy);
        self
    }

    fn limit(&self) -> usize {
        self.max_message_bytes
            .unwrap_or(crate::codec::DecodeOptions::DEFAULT_MAX_BYTES)
    }
}

impl Dialled {
    /// Connect to a URL, with the bearer token S2 Connect's session initiation issued.
    ///
    /// `S2C §Authentication`: "the client **must** authenticate itself using the
    /// commToken in the authorization header of the websocket connection request".
    ///
    /// TLS is verified against the **public** PKI, which is right for a WAN endpoint and
    /// wrong for a LAN one: a `wss://EVSE1038.local/s2` certificate is self-signed, and
    /// what makes it trustworthy is the CA pinned during pairing. Use
    /// [`connect_with_policy`](Self::connect_with_policy) there.
    pub async fn connect(url: &str, bearer: Option<&str>) -> Result<Self, Error> {
        Self::open(
            url,
            &WebSocketOptions {
                bearer,
                ..WebSocketOptions::default()
            },
        )
        .await
    }

    /// Connect with everything spelled out: bearer, size cap and TLS policy.
    ///
    /// A `wss://` dial always supplies its own
    /// [`Connector::Rustls`](tokio_tungstenite::Connector::Rustls), built from
    /// [`default_provider`](crate::connect::tls::default_provider): the application's
    /// provider if it installed one, this build's otherwise, and an [`Error::Transport`]
    /// rather than a panic when there is none. Letting `rustls` resolve its own provider
    /// panics when no provider feature is on and panics again when two are (D52).
    ///
    /// Gives up after [`DIAL_LIMIT`].
    pub async fn open(url: &str, options: &WebSocketOptions<'_>) -> Result<Self, Error> {
        use crate::connect::tls::TlsPolicy;

        // A session must never run unauthenticated: the pairing-only policy exists for the
        // four pairing requests and nothing else.
        if let Some(policy) = options.policy
            && !policy.authenticates()
        {
            return Err(Error::Transport(
                "a session must not run under the pairing-only TLS policy".to_string(),
            ));
        }
        let web = TlsPolicy::Web;
        let policy = options.policy.unwrap_or(&web);
        let dial = Self::dial(
            url,
            options.bearer,
            policy,
            options.limit(),
            options.allow_insecure_bearer,
        );
        tokio::time::timeout(DIAL_LIMIT.into(), dial)
            .await
            .map_err(|_| Error::TimedOut("connecting"))?
    }

    /// Connect under a [`TlsPolicy`](crate::connect::tls::TlsPolicy) — which, after a LAN
    /// pairing, is the CA that pairing pinned.
    ///
    /// This is the one to use in a LAN, with the policy `connect::client::Session::policy`
    /// returns. No public root vouches for a LAN certificate, so [`connect`](Self::connect)
    /// fails there.
    ///
    /// ```no_run
    /// # use s2_kit::{connect::tls::TlsPolicy, io::WebSocket};
    /// # async fn run(policy: &TlsPolicy, url: &str, token: &str)
    /// # -> Result<(), Box<dyn std::error::Error>> {
    /// let socket = WebSocket::connect_with_policy(url, Some(token), policy).await?;
    /// # let _ = socket;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn connect_with_policy(
        url: &str,
        bearer: Option<&str>,
        policy: &crate::connect::tls::TlsPolicy,
    ) -> Result<Self, Error> {
        Self::open(
            url,
            &WebSocketOptions {
                bearer,
                policy: Some(policy),
                ..WebSocketOptions::default()
            },
        )
        .await
    }

    async fn dial(
        url: &str,
        bearer: Option<&str>,
        policy: &crate::connect::tls::TlsPolicy,
        max_message_bytes: usize,
        allow_insecure_bearer: bool,
    ) -> Result<Self, Error> {
        let mut request = url
            .into_client_request()
            .map_err(|e| Error::Transport(e.to_string()))?;
        // Off the parsed URI rather than off the string: `IntoClientRequest` has already
        // done the work, and a `ws://` dial should not pay for a certificate verifier it
        // will never consult.
        let connector = if request
            .uri()
            .scheme_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("wss"))
        {
            let client = crate::connect::tls::TlsClient::new(policy)
                .map_err(|e| Error::Transport(e.to_string()))?;
            Some(tokio_tungstenite::Connector::Rustls(client.config()))
        } else {
            None
        };
        if bearer.is_some() && connector.is_none() && !allow_insecure_bearer {
            return Err(Error::Transport(
                "refusing to send a bearer token over plaintext ws:// (S2C §Encrypted connection)"
                    .to_string(),
            ));
        }
        if let Some(token) = bearer {
            let value = alloc::format!("Bearer {token}")
                .parse()
                .map_err(|_| Error::Transport("invalid bearer token".to_string()))?;
            request.headers_mut().insert("Authorization", value);
        }
        // The cap has to be here rather than only in the codec: by the time `decode`
        // measures a frame, the library has already buffered every byte of it. The
        // library's own defaults are 64 MiB per message and 16 MiB per frame, which is
        // sixty-four megabytes an unauthenticated peer can make a gateway hold before
        // anything of this crate's runs.
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(max_message_bytes))
            .max_frame_size(Some(max_message_bytes));
        let (stream, _) = tokio_tungstenite::connect_async_tls_with_config(
            request,
            Some(config),
            false,
            connector,
        )
        .await
        .map_err(|e| Error::Transport(e.to_string()))?;
        Ok(Self { stream })
    }
}

impl<S> WebSocket<S> {
    /// Wrap an already-established WebSocket — one a server accepted, for instance.
    pub fn from_stream(stream: tokio_tungstenite::WebSocketStream<S>) -> Self {
        Self { stream }
    }
}

impl<S> TextTransport for WebSocket<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    async fn send_text(&mut self, text: &str) -> Result<(), Error> {
        self.stream
            .feed(WsMessage::text(text))
            .await
            .map_err(|e| Error::Transport(e.to_string()))
    }

    async fn ping(&mut self) -> Result<(), Error> {
        self.stream
            .feed(WsMessage::Ping(tokio_tungstenite::tungstenite::Bytes::new()))
            .await
            .map_err(|e| Error::Transport(e.to_string()))
    }

    async fn flush(&mut self) -> Result<(), Error> {
        self.stream
            .flush()
            .await
            .map_err(|e| Error::Transport(e.to_string()))
    }

    async fn recv(&mut self) -> Result<Option<Received>, Error> {
        loop {
            match self.stream.next().await {
                // The stream ended, or the peer said goodbye: the same thing to a session.
                None | Some(Ok(WsMessage::Close(_))) => return Ok(None),
                Some(Err(e)) => return Err(Error::Transport(e.to_string())),
                Some(Ok(WsMessage::Text(text))) => {
                    return Ok(Some(Received::Text(text.to_string())));
                }
                // Answering a ping is the library's job; both prove the peer is there.
                Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_))) => {
                    return Ok(Some(Received::Alive));
                }
                Some(Ok(WsMessage::Frame(_))) => {}
                // A binary frame is not S2.
                Some(Ok(WsMessage::Binary(_))) => {
                    return Err(Error::UnexpectedFrame("binary".to_string()));
                }
            }
        }
    }

    async fn close(&mut self) {
        let _ = self.stream.close(None).await;
    }
}

/// Pumps a session over a transport.
///
/// One [`step`](Self::step) sends everything the session wants to send, then waits for
/// whichever comes first: an inbound frame, the session's next deadline, or the keep-alive
/// interval. The application keeps the loop.
///
/// Nothing here fails. A transport that breaks, goes silent or stops accepting writes ends
/// the session, and the session says so with its `Closed` event.
pub struct Driver<T> {
    transport: T,
    ping_interval: Duration,
    write_limit: Duration,
    /// How long silence may last before the transport is treated as gone.
    idle_limit: Option<Duration>,
    /// The session's clock. Replaceable so that a test can drive a driver too. Everything
    /// about the link itself is timed with [`Instant`], which no clock change moves.
    now: fn() -> Timestamp,
    /// The message being handed over. It stays here until the transport has taken it, so
    /// that a dropped step loses nothing.
    in_flight: Option<String>,
    /// Since when something handed to the transport has not gone out, or could not be
    /// handed over.
    writing_since: Option<Instant>,
    /// When a keep-alive was last sent, or the first step began.
    ///
    /// Not when the current step began: a busy connection needs pings too. `S2C
    /// §Keepalive & heartbeat`: an implementation "**must not** wait more than 60 seconds
    /// between sending ping frames".
    last_ping: Option<Instant>,
    /// When the peer was last heard from — any frame at all — or the first step began.
    last_heard: Option<Instant>,
    /// The span every log line of this session is recorded in.
    ///
    /// One per driver, so per session: an operator filtering a fleet's logs by a resource
    /// id set here sees that resource's conversation and nothing else.
    #[cfg(feature = "tracing")]
    span: tracing::Span,
    /// The state last recorded on the span, so a transition is logged once.
    #[cfg(feature = "tracing")]
    recorded_state: Option<SessionState>,
}

impl<T: TextTransport> Driver<T> {
    /// A driver over this transport.
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            ping_interval: PING_INTERVAL,
            write_limit: WRITE_LIMIT,
            idle_limit: Some(IDLE_LIMIT),
            now: Timestamp::now,
            in_flight: None,
            writing_since: None,
            last_ping: None,
            last_heard: None,
            #[cfg(feature = "tracing")]
            span: tracing::info_span!(
                "s2.session",
                state = tracing::field::Empty,
                version = tracing::field::Empty,
            ),
            #[cfg(feature = "tracing")]
            recorded_state: None,
        }
    }

    /// Record this session's log lines in `span` instead of the default `s2.session`.
    ///
    /// The way to put a resource id, a peer address or a tenant on every line:
    ///
    /// ```ignore
    /// let driver = Driver::new(socket).with_span(tracing::info_span!(
    ///     "s2.session",
    ///     resource = %resource_id,
    ///     state = tracing::field::Empty,
    ///     version = tracing::field::Empty,
    /// ));
    /// ```
    ///
    /// Declare `state` and `version` as empty fields to have the driver fill them in;
    /// `tracing` ignores a record of a field the span did not declare.
    #[cfg(feature = "tracing")]
    #[must_use]
    pub fn with_span(mut self, span: tracing::Span) -> Self {
        self.span = span;
        self
    }

    /// Give the session a different clock — a virtual one, in a test.
    #[must_use]
    pub fn with_clock(mut self, now: fn() -> Timestamp) -> Self {
        self.now = now;
        self
    }

    /// Treat the transport as gone after this long without a frame from the peer, or
    /// never (`None`). Defaults to [`IDLE_LIMIT`]; keep it a few ping intervals long.
    #[must_use]
    pub fn with_idle_limit(mut self, limit: Option<Duration>) -> Self {
        self.idle_limit = limit;
        self
    }

    /// Send pings at a different interval. S2 Connect allows up to sixty seconds.
    #[must_use]
    pub fn with_ping_interval(mut self, interval: Duration) -> Self {
        self.ping_interval = interval;
        self
    }

    /// Treat the transport as gone when a write takes longer than this. Defaults to
    /// [`WRITE_LIMIT`].
    #[must_use]
    pub fn with_write_limit(mut self, limit: Duration) -> Self {
        self.write_limit = limit;
        self
    }

    /// The transport, for a caller that wants to close it itself.
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Run one step of a session, whichever role it is. Opens it first if need be.
    ///
    /// Once the session is over, a step sends what is left and closes the transport.
    ///
    /// # Cancel safety
    ///
    /// A step may be dropped at any point, in a `select!` for instance. What the session
    /// had queued is still sent once and in order by the steps that follow.
    pub async fn step<R: Role>(&mut self, session: &mut Session<R>) {
        #[cfg(feature = "tracing")]
        {
            use tracing::Instrument as _;
            let span = self.span.clone();
            self.guarded_step(session).instrument(span).await;
            self.record_state(session);
        }
        #[cfg(not(feature = "tracing"))]
        self.guarded_step(session).await;
    }

    /// Run a session until it closes, and say why it did.
    ///
    /// The application sees every event through the callback, `Closed` included, but no
    /// longer owns the loop. For anything that wants to do other work beside the session,
    /// use [`step`](Self::step).
    pub async fn run<R, F>(&mut self, session: &mut Session<R>, mut on_event: F) -> CloseReason
    where
        R: Role,
        F: FnMut(R::Event, &mut Session<R>),
    {
        loop {
            self.step(session).await;
            while let Some(event) = session.poll_event() {
                on_event(event, session);
            }
            if let SessionState::Closed(reason) = session.state() {
                let reason = reason.clone();
                // The goodbye, if there is one, and the transport.
                self.step(session).await;
                return reason;
            }
        }
    }

    /// Record a state transition on the session span, once per transition.
    #[cfg(feature = "tracing")]
    fn record_state<R: Role>(&mut self, session: &Session<R>) {
        if self.recorded_state.as_ref() == Some(session.state()) {
            return;
        }
        let state = alloc::format!("{:?}", session.state());
        self.span.record("state", state.as_str());
        if let Some(version) = session.negotiated_version() {
            self.span.record("version", version.as_str());
        }
        self.span
            .in_scope(|| tracing::info!(state = %state, "session state"));
        self.recorded_state = Some(session.state().clone());
    }

    /// A step, with every failure turned into the end of the session.
    async fn guarded_step<R: Role>(&mut self, session: &mut Session<R>) {
        session.open((self.now)());
        if session.state().is_closed() {
            // Best effort: the session has already said how it ended.
            let _ = self.flush(session).await;
            self.close().await;
            return;
        }
        if let Err(error) = self.try_step(session).await {
            crate::trace::event!(warn, error = %error, "the transport failed");
            session.close_with(CloseReason::TransportFailed(error.to_string()));
            // Nothing more can be sent, and a half-sent message must not be retried.
            while session.poll_transmit().is_some() {}
            self.in_flight = None;
        }
    }

    async fn try_step<R: Role>(&mut self, session: &mut Session<R>) -> Result<(), Error> {
        self.flush(session).await?;
        match self.wait(session.poll_timeout()).await? {
            Wake::Text(text) => {
                let inbound = session.handle_text(&text, (self.now)());
                // Never the payload: a message body can carry a household's consumption,
                // and the identifiers are enough to find the exchange in a capture.
                crate::trace::event!(
                    debug,
                    message_id = ?inbound.message_id,
                    kind = ?inbound.kind,
                    status = ?inbound.status,
                    violations = inbound.report.violations().len(),
                    "received"
                );
                // A refusal is the thing an operator actually needs to see, and the rule
                // identifier is what makes it greppable across a fleet.
                if !inbound.accepted() {
                    crate::trace::event!(
                        warn,
                        message_id = ?inbound.message_id,
                        kind = ?inbound.kind,
                        status = ?inbound.status,
                        diagnostic = ?inbound.report.diagnostic_label(),
                        "refused an inbound message"
                    );
                }
            }
            Wake::Timeout => {
                crate::trace::event!(trace, "deadline reached");
                session.handle_timeout((self.now)());
            }
            Wake::Ping => {
                self.within_limit(async |transport, _| transport.ping().await)
                    .await?;
                self.last_ping = Some(Instant::now());
            }
            Wake::Alive => {}
            Wake::Closed => {
                crate::trace::event!(info, "the transport closed");
                session.transport_closed();
            }
            Wake::Idle => {
                crate::trace::event!(warn, "nothing heard from the peer within the idle limit");
                session.close_with(CloseReason::Silent);
            }
        }
        self.flush(session).await
    }

    /// Send everything the session has queued.
    async fn flush<R: Role>(&mut self, session: &mut Session<R>) -> Result<(), Error> {
        loop {
            if self.in_flight.is_none() {
                let Some(out) = session.poll_transmit() else {
                    break;
                };
                crate::trace::event!(
                    debug,
                    kind = %out.kind.as_str(),
                    message_id = ?out.message_id,
                    bytes = out.text.len(),
                    "sending"
                );
                self.in_flight = Some(out.text);
            }
            self.within_limit(async |transport, in_flight| {
                if let Some(text) = in_flight {
                    transport.send_text(text).await?;
                    // No `await` between the two: taken by the transport, or still here.
                    *in_flight = None;
                }
                Ok(())
            })
            .await?;
        }
        if self.writing_since.is_some() {
            self.within_limit(async |transport, _| transport.flush().await)
                .await?;
            self.writing_since = None;
        }
        Ok(())
    }

    /// Write to the transport, giving up at the write limit. The limit covers everything
    /// since the transport was last known to be empty, dropped attempts included.
    async fn within_limit<W>(&mut self, write: W) -> Result<(), Error>
    where
        W: AsyncFnOnce(&mut T, &mut Option<String>) -> Result<(), Error>,
    {
        let since = *self.writing_since.get_or_insert_with(Instant::now);
        let work = write(&mut self.transport, &mut self.in_flight);
        tokio::time::timeout_at(since + self.write_limit.into(), work)
            .await
            .unwrap_or(Err(Error::TimedOut("writing to the transport")))
    }

    async fn close(&mut self) {
        let _ = tokio::time::timeout(self.write_limit.into(), self.transport.close()).await;
    }

    /// Wait for a frame or for the first thing that is due.
    async fn wait(&mut self, deadline: Option<Timestamp>) -> Result<Wake, Error> {
        // The first step starts both clocks: a socket that has just been opened does not
        // need proof that it is alive.
        let started = Instant::now();
        let pinged = *self.last_ping.get_or_insert(started);
        let heard = *self.last_heard.get_or_insert(started);
        let mut due = pinged + self.ping_interval.into();
        let mut wake = Wake::Ping;
        if let Some(limit) = self.idle_limit
            && heard + limit.into() < due
        {
            due = heard + limit.into();
            wake = Wake::Idle;
        }
        if let Some(at) = deadline {
            let left = at.saturating_duration_since((self.now)());
            // `checked_add`: a schedule may reach further than an `Instant` can.
            if let Some(at) = started.checked_add(left.into())
                && at < due
            {
                due = at;
                wake = Wake::Timeout;
            }
        }
        // What is overdue goes first, or a peer that never stops talking would postpone
        // it for ever. Silence is the exception: a frame may be waiting to disprove it.
        if due <= started && !matches!(wake, Wake::Idle) {
            return Ok(wake);
        }

        let frame = tokio::select! {
            biased;
            frame = self.transport.recv() => frame?,
            () = tokio::time::sleep_until(due) => return Ok(wake),
        };
        self.last_heard = Some(Instant::now());
        Ok(match frame {
            Some(Received::Text(text)) => Wake::Text(text),
            Some(Received::Alive) => Wake::Alive,
            None => Wake::Closed,
        })
    }
}

enum Wake {
    Text(String),
    Timeout,
    Ping,
    Alive,
    Closed,
    Idle,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{RmConfig, RmEvent, RmSession};
    use crate::types::common::{CommodityQuantity, PowerMeasurement, PowerValue};
    use alloc::collections::VecDeque;
    use alloc::vec::Vec;

    /// A transport that hands back a script, records what was written, and can fail or
    /// stall.
    #[derive(Default)]
    struct Scripted {
        inbound: VecDeque<String>,
        /// Handed over, then flushed.
        buffer: Vec<String>,
        outbound: Vec<String>,
        pings: usize,
        closed: bool,
        /// How often `send_text`, `ping` and `flush` yield first.
        yields: usize,
        /// Everything written waits for ever.
        stalled: bool,
        /// The next read fails.
        broken: bool,
        /// Send a frame of nothing this often, for ever.
        chatter: Option<core::time::Duration>,
    }

    impl Scripted {
        async fn pause(&self) {
            for _ in 0..self.yields {
                tokio::task::yield_now().await;
            }
            if self.stalled {
                core::future::pending::<()>().await;
            }
        }
    }

    impl TextTransport for Scripted {
        async fn send_text(&mut self, text: &str) -> Result<(), Error> {
            self.pause().await;
            self.buffer.push(text.to_string());
            Ok(())
        }
        async fn ping(&mut self) -> Result<(), Error> {
            self.pause().await;
            self.pings += 1;
            Ok(())
        }
        async fn flush(&mut self) -> Result<(), Error> {
            self.pause().await;
            self.outbound.append(&mut self.buffer);
            Ok(())
        }
        async fn recv(&mut self) -> Result<Option<Received>, Error> {
            if self.broken {
                return Err(Error::Transport("reset by peer".to_string()));
            }
            if let Some(text) = self.inbound.pop_front() {
                return Ok(Some(Received::Text(text)));
            }
            match self.chatter {
                Some(gap) => tokio::time::sleep(gap).await,
                None => core::future::pending().await,
            }
            Ok(Some(Received::Alive))
        }
        async fn close(&mut self) {
            self.pause().await;
            self.closed = true;
        }
    }

    fn clock() -> Timestamp {
        "2024-01-01T12:00:00Z"
            .parse()
            .unwrap_or(Timestamp::UNIX_EPOCH)
    }

    fn rm() -> RmSession {
        RmSession::new(RmConfig::default(), crate::testing::battery_details())
    }

    fn events(rm: &mut RmSession) -> Vec<RmEvent> {
        core::iter::from_fn(|| rm.poll_event()).collect()
    }

    const HANDSHAKE: &str = r#"{"message_type":"Handshake","message_id":"c1","role":"CEM","supported_protocol_versions":["1.0.0"]}"#;
    const RESPONSE: &str = r#"{"message_type":"HandshakeResponse","message_id":"c2","selected_protocol_version":"1.0.0"}"#;

    #[tokio::test]
    async fn a_step_opens_flushes_and_feeds_back_what_arrives() {
        let mut rm = rm();
        let transport = Scripted {
            inbound: VecDeque::from([HANDSHAKE.to_string()]),
            ..Scripted::default()
        };
        let mut driver = Driver::new(transport).with_clock(clock);
        driver.step(&mut rm).await;

        let written = &driver.transport_mut().outbound;
        assert!(written[0].contains(r#""message_type":"Handshake""#));
        // And the CEM's handshake was answered.
        assert!(written[1].contains("ReceptionStatus"));
    }

    #[tokio::test]
    async fn a_step_dropped_at_any_await_loses_and_repeats_nothing() {
        use futures_util::FutureExt as _;
        // Every poll is a chance to be dropped, so take every one of them.
        let mut rm = rm();
        let transport = Scripted {
            inbound: VecDeque::from([HANDSHAKE.to_string(), RESPONSE.to_string()]),
            yields: 1,
            ..Scripted::default()
        };
        let mut driver = Driver::new(transport).with_clock(clock);
        for polls in 1..6 {
            for _ in 0..40 {
                let mut step = core::pin::pin!(driver.step(&mut rm));
                for _ in 0..polls {
                    if (&mut step).now_or_never().is_some() {
                        break;
                    }
                }
            }
        }
        let kinds: Vec<_> = driver
            .transport_mut()
            .outbound
            .iter()
            .map(|text| crate::codec::peek(text).unwrap().kind.unwrap().as_str())
            .collect();
        assert_eq!(
            kinds,
            [
                "Handshake",
                "ReceptionStatus",
                "ReceptionStatus",
                "ResourceManagerDetails"
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_that_never_finishes_ends_the_session() {
        let mut rm = rm();
        let transport = Scripted {
            stalled: true,
            ..Scripted::default()
        };
        let mut driver = Driver::new(transport).with_clock(clock);
        let started = Instant::now();
        let reason = driver.run(&mut rm, |_, _| {}).await;
        assert!(
            matches!(reason, CloseReason::TransportFailed(_)),
            "{reason}"
        );
        // One limit for the write, one for the goodbye.
        assert!(started.elapsed() <= core::time::Duration::from(WRITE_LIMIT) * 2);
    }

    #[tokio::test]
    async fn a_broken_transport_is_heard_as_the_end_of_the_session() {
        let mut rm = rm();
        let transport = Scripted {
            broken: true,
            ..Scripted::default()
        };
        let mut driver = Driver::new(transport).with_clock(clock);
        let mut closed = None;
        let reason = driver
            .run(&mut rm, |event, _| {
                if let RmEvent::Closed {
                    reason,
                    reconnect_after,
                    ..
                } = event
                {
                    closed = Some((reason, reconnect_after.is_some()));
                }
            })
            .await;
        assert_eq!(closed, Some((reason, true)));
        assert!(driver.transport_mut().closed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_link_that_goes_silent_is_closed_rather_than_pinged_for_ever() {
        // A half-open TCP connection answers nothing — not a message, not a pong.
        let mut rm = rm();
        let mut driver = Driver::new(Scripted::default()).with_clock(clock);
        assert_eq!(driver.run(&mut rm, |_, _| {}).await, CloseReason::Silent);
        assert!(driver.transport_mut().pings >= 2, "it was pinged first");
        assert!(driver.transport_mut().closed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wall_clock_that_jumps_neither_closes_nor_silences_a_healthy_link() {
        fn jumping() -> Timestamp {
            use core::sync::atomic::{AtomicU32, Ordering};
            static CALLS: AtomicU32 = AtomicU32::new(0);
            // Alternately today and a day ago.
            let n = CALLS.fetch_add(1, Ordering::Relaxed);
            let back = Duration::from_secs(u64::from(n % 2) * 86_400);
            clock().checked_sub(back).unwrap()
        }
        let mut rm = rm();
        let transport = Scripted {
            chatter: Some(core::time::Duration::from_secs(1)),
            ..Scripted::default()
        };
        let mut driver = Driver::new(transport).with_clock(jumping);
        let started = Instant::now();
        while started.elapsed() < core::time::Duration::from_secs(301) {
            driver.step(&mut rm).await;
        }
        assert!(!rm.state().is_closed(), "{:?}", events(&mut rm));
        // Every thirty seconds, although the link was never idle that long.
        assert_eq!(driver.transport_mut().pings, 10);
    }

    #[tokio::test(start_paused = true)]
    async fn an_application_can_send_beside_a_step() {
        let mut rm = rm();
        let transport = Scripted {
            inbound: VecDeque::from([HANDSHAKE.to_string(), RESPONSE.to_string()]),
            ..Scripted::default()
        };
        let mut driver = Driver::new(transport).with_clock(clock);
        let (readings, mut queue) = tokio::sync::mpsc::channel(4);
        let reading = PowerMeasurement {
            message_id: crate::types::Id::new_const("reading"),
            measurement_timestamp: clock(),
            values: alloc::vec![PowerValue::new(
                CommodityQuantity::ElectricPower3PhaseSymmetric,
                1.0,
            )],
        };
        tokio::spawn(async move {
            tokio::time::sleep(core::time::Duration::from_secs(1)).await;
            readings.send(reading).await.unwrap();
        });
        let mut sent = false;
        while !sent {
            tokio::select! {
                () = driver.step(&mut rm) => {}
                Some(reading) = queue.recv() => {
                    rm.send(reading, clock()).unwrap();
                    sent = true;
                }
            }
        }
        driver.step(&mut rm).await;
        let last = driver.transport_mut().outbound.last().unwrap();
        assert!(last.contains("PowerMeasurement"), "{last}");
    }
}
