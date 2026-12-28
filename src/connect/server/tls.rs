//! Serving a router over TLS, to clients that may not mean well.
//!
//! The pairing operations need no credentials, so every stage of a connection has a limit.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::future::{Future, poll_fn};
use core::net::IpAddr;
use core::pin::Pin;
use core::task::{Context, Poll, ready};
use core::time::Duration;
use std::io;
use std::net::SocketAddr;
use std::sync::{Mutex, PoisonError};

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, Sleep, sleep, timeout};
use tower_service::Service as _;

/// What one client, and all of them, may take of a server.
///
/// Connections beyond a limit are closed at once. An S2 WebSocket is authenticated, and
/// there is one for each pairing, so once open it no longer counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Connections at once.
    pub connections: usize,
    /// Connections at once from one address.
    pub connections_per_peer: usize,
    /// For the TLS handshake.
    pub handshake: Duration,
    /// Until the headers of the first request, or of the next one, are complete.
    pub idle: Duration,
    /// To read a request's body and answer it. Longer than
    /// [`LONG_POLL_HOLD`](crate::connect::proto::LONG_POLL_HOLD).
    pub request: Duration,
    /// For a client to take what is sent to it. This one covers WebSockets too.
    pub write: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 256,
            connections_per_peer: 32,
            handshake: Duration::from_secs(10),
            idle: Duration::from_secs(15),
            request: Duration::from_secs(30),
            write: Duration::from_secs(20),
        }
    }
}

/// How long to wait after `accept` fails, usually for want of file descriptors.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// How long requests under way may take to finish at shutdown.
const GRACE: Duration = Duration::from_secs(5);

/// Serve a router over TLS until `shutdown` completes, with the default [`Limits`].
///
/// Nothing else ends it: a failed handshake or a failed `accept` concerns one connection.
/// At shutdown, open WebSockets are closed and requests under way get a few seconds.
///
/// ```no_run
/// use s2_kit::connect::server::serve;
/// use s2_kit::connect::tls::LanCa;
///
/// # async fn run(router: axum::Router, ca: LanCa) -> Result<(), Box<dyn std::error::Error>> {
/// let identity = ca.issue(["EVSE1038.local"])?;
/// let listener = tokio::net::TcpListener::bind("0.0.0.0:443").await?;
/// serve(listener, identity.server_config()?, router, async {
///     let _ = tokio::signal::ctrl_c().await;
/// })
/// .await;
/// # Ok(())
/// # }
/// ```
pub async fn serve(
    listener: TcpListener,
    config: Arc<rustls::ServerConfig>,
    router: axum::Router,
    shutdown: impl Future<Output = ()> + Send,
) {
    serve_with(listener, config, router, shutdown, Limits::default()).await;
}

/// [`serve`] with other [`Limits`].
pub async fn serve_with(
    listener: TcpListener,
    config: Arc<rustls::ServerConfig>,
    router: axum::Router,
    shutdown: impl Future<Output = ()> + Send,
    limits: Limits,
) {
    let accept = move |cx: &mut Context<'_>| listener.poll_accept(cx);
    run(accept, config, router, shutdown, limits).await;
}

async fn run(
    mut accept: impl FnMut(&mut Context<'_>) -> Poll<io::Result<(TcpStream, SocketAddr)>>,
    config: Arc<rustls::ServerConfig>,
    router: axum::Router,
    shutdown: impl Future<Output = ()>,
    limits: Limits,
) {
    let acceptor = tokio_rustls::TlsAcceptor::from(config);
    let slots = Arc::new(Slots::default());
    // `stopping` asks connections to finish; `stopped` ends those that have not.
    let (stopping, _) = watch::channel(false);
    let (stopped, _) = watch::channel(false);
    let mut connections = JoinSet::new();
    let mut shutdown = core::pin::pin!(shutdown);
    loop {
        let accepted = tokio::select! {
            biased;
            () = &mut shutdown => break,
            // Only to drop the ones that are done.
            Some(_) = connections.join_next() => continue,
            accepted = poll_fn(&mut accept) => accepted,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(e) => {
                crate::trace::event!(warn, error = %e, "could not accept a connection");
                tokio::select! {
                    () = &mut shutdown => break,
                    () = sleep(ACCEPT_RETRY) => continue,
                }
            }
        };
        let Some(slot) = Slots::take(&slots, peer.ip(), limits) else {
            crate::trace::event!(warn, peer = %peer, "too many connections");
            continue;
        };
        let stream = Guarded::new(stream, limits.write, stopped.subscribe());
        let acceptor = acceptor.clone();
        let router = router.clone();
        let mut stopping = stopping.subscribe();
        connections.spawn(async move {
            let _slot = slot;
            let Ok(Ok(stream)) = timeout(limits.handshake, acceptor.accept(stream)).await else {
                return;
            };
            let service = hyper::service::service_fn(move |request| {
                answer(router.clone(), request, peer, limits)
            });
            let mut connection = core::pin::pin!(
                hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(limits.idle)
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades()
            );
            tokio::select! {
                _ = &mut connection => {}
                () = async { let _ = stopping.wait_for(|stopping| *stopping).await; } => {
                    connection.as_mut().graceful_shutdown();
                    let _ = connection.await;
                }
            }
        });
    }
    drop(accept);
    stopping.send_replace(true);
    let _ = timeout(GRACE, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    stopped.send_replace(true);
}

async fn answer(
    mut router: axum::Router,
    request: hyper::Request<hyper::body::Incoming>,
    peer: SocketAddr,
    limits: Limits,
) -> Result<Response, core::convert::Infallible> {
    let mut request = request.map(axum::body::Body::new);
    // The same-subnet check reads it.
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(peer));
    match timeout(limits.request, router.call(request)).await {
        Ok(response) => response,
        Err(_) => Ok(StatusCode::REQUEST_TIMEOUT.into_response()),
    }
}

/// How many connections each address has.
#[derive(Debug, Default)]
struct Slots(Mutex<BTreeMap<IpAddr, usize>>);

struct Slot {
    slots: Arc<Slots>,
    peer: IpAddr,
}

impl Slots {
    fn take(slots: &Arc<Self>, peer: IpAddr, limits: Limits) -> Option<Slot> {
        let peer = peer.to_canonical();
        let mut taken = slots.0.lock().unwrap_or_else(PoisonError::into_inner);
        if taken.values().sum::<usize>() >= limits.connections {
            return None;
        }
        let mine = taken.entry(peer).or_default();
        if *mine >= limits.connections_per_peer {
            return None;
        }
        *mine += 1;
        Some(Slot {
            slots: slots.clone(),
            peer,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut taken = self.slots.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(mine) = taken.get_mut(&self.peer) {
            *mine -= 1;
            if *mine == 0 {
                taken.remove(&self.peer);
            }
        }
    }
}

/// A connection that fails when its peer stops reading, or when the server stops.
///
/// It is below TLS, so it covers what becomes of the connection after an upgrade as well.
struct Guarded {
    stream: TcpStream,
    limit: Duration,
    /// Running while a write is waiting.
    stalled: Option<Pin<Box<Sleep>>>,
    stopped: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Guarded {
    fn new(stream: TcpStream, limit: Duration, mut stopped: watch::Receiver<bool>) -> Self {
        // S2 messages are small and answered one by one.
        let _ = stream.set_nodelay(true);
        Self {
            stream,
            limit,
            stalled: None,
            stopped: Box::pin(async move {
                let _ = stopped.wait_for(|stopped| *stopped).await;
            }),
        }
    }

    fn write<T>(
        &mut self,
        cx: &mut Context<'_>,
        write: impl FnOnce(Pin<&mut TcpStream>, &mut Context<'_>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        let written = write(Pin::new(&mut self.stream), cx);
        if written.is_ready() {
            self.stalled = None;
            return written;
        }
        let limit = self.limit;
        let stalled = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(Instant::now() + limit)));
        ready!(stalled.as_mut().poll(cx));
        Poll::Ready(Err(io::ErrorKind::TimedOut.into()))
    }
}

impl AsyncRead for Guarded {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.stopped.as_mut().poll(cx).is_ready() {
            // Not polled again: the stream has failed for good.
            self.stopped = Box::pin(core::future::ready(()));
            return Poll::Ready(Err(io::ErrorKind::ConnectionAborted.into()));
        }
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Guarded {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.write(cx, |stream, cx| stream.poll_write(cx, buf))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.write(cx, TcpStream::poll_flush)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.write(cx, TcpStream::poll_shutdown)
    }
}

#[cfg(all(test, any(feature = "tls-ring", feature = "tls-aws-lc-rs")))]
mod tests {
    use super::*;
    use crate::connect::tls::{LanCa, SelfSignedEndpoint, TlsClient, TlsPolicy};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    async fn listen() -> (SelfSignedEndpoint, TcpListener, SocketAddr) {
        let identity = LanCa::generate().unwrap().issue(["localhost"]).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        (identity, listener, address)
    }

    async fn get(address: SocketAddr) -> tokio_rustls::client::TlsStream<TcpStream> {
        let tls = TlsClient::new(&TlsPolicy::LanPairingOnly).unwrap();
        let stream = TcpStream::connect(address).await.unwrap();
        let mut stream = tokio_rustls::TlsConnector::from(tls.config())
            .connect("localhost".try_into().unwrap(), stream)
            .await
            .unwrap();
        let request = b"GET / HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n";
        stream.write_all(request).await.unwrap();
        stream
    }

    #[tokio::test]
    async fn a_failed_accept_does_not_end_the_server() {
        let (identity, listener, address) = listen().await;
        let mut failures = 2;
        let accept = move |cx: &mut Context<'_>| {
            if failures > 0 {
                failures -= 1;
                // What running out of file descriptors looks like.
                return Poll::Ready(Err(io::Error::from_raw_os_error(24)));
            }
            listener.poll_accept(cx)
        };
        let app = axum::Router::new().fallback(|| async { "still here" });
        let config = identity.server_config().unwrap();
        tokio::spawn(async move {
            run(
                accept,
                config,
                app,
                core::future::pending(),
                Limits::default(),
            )
            .await;
        });
        let mut answer = String::new();
        let _ = get(address).await.read_to_string(&mut answer).await;
        assert!(answer.ends_with("still here"), "{answer}");
    }

    /// The features of `rustls` are the application's as much as ours, and it may have
    /// turned TLS 1.2 on. What is accepted and offered must not depend on it.
    #[tokio::test]
    async fn tls_1_2_is_neither_accepted_nor_offered() {
        let (identity, listener, address) = listen().await;
        let config = identity.server_config().unwrap();
        let app = axum::Router::new();
        tokio::spawn(serve(listener, config, app, core::future::pending()));

        // A `ClientHello` without `supported_versions`, which is what TLS 1.2 sends.
        let mut hello = alloc::vec![0x03, 0x03];
        hello.extend([7; 32]); // random
        hello.push(0); // no session
        hello.extend([0, 2, 0xC0, 0x2B]); // ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
        hello.extend([1, 0]); // no compression
        let extensions = [
            0, 10, 0, 4, 0, 2, 0, 0x17, // supported_groups: secp256r1
            0, 13, 0, 4, 0, 2, 4, 3, // signature_algorithms: ecdsa_secp256r1_sha256
        ];
        hello.extend([0, u8::try_from(extensions.len()).unwrap()]);
        hello.extend(extensions);
        let length = u8::try_from(hello.len()).unwrap();
        let mut record = alloc::vec![0x16, 3, 1, 0, length + 4, 1, 0, 0, length];
        record.extend(hello);
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(&record).await.unwrap();
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer).await;
        // A fatal alert, `protocol_version`, and nothing else.
        assert_eq!(answer, [0x15, 3, 3, 0, 2, 2, 70]);

        // Our own hello offers TLS 1.3 alone.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let tls = TlsClient::new(&TlsPolicy::LanPairingOnly).unwrap();
        let dial = tokio::spawn(async move {
            let stream = TcpStream::connect(address).await.unwrap();
            tokio_rustls::TlsConnector::from(tls.config())
                .connect("localhost".try_into().unwrap(), stream)
                .await
        });
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut header = [0; 5];
        stream.read_exact(&mut header).await.unwrap();
        let mut hello = alloc::vec![0; usize::from(u16::from_be_bytes([header[3], header[4]]))];
        stream.read_exact(&mut hello).await.unwrap();
        let only_1_3 = [0, 43, 0, 3, 2, 3, 4];
        assert!(hello.windows(only_1_3.len()).any(|w| w == only_1_3));
        drop(stream);
        assert!(dial.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn a_client_that_does_not_read_is_dropped() {
        const LENGTH: usize = 64 * 1024 * 1024;
        let (identity, listener, address) = listen().await;
        let app = axum::Router::new().fallback(|| async { "x".repeat(LENGTH) });
        let limits = Limits {
            write: Duration::from_millis(200),
            ..Limits::default()
        };
        let config = identity.server_config().unwrap();
        tokio::spawn(serve_with(
            listener,
            config,
            app,
            core::future::pending(),
            limits,
        ));
        let mut stream = get(address).await;
        sleep(Duration::from_secs(1)).await;
        let mut answer = Vec::new();
        let _ = timeout(Duration::from_secs(5), stream.read_to_end(&mut answer))
            .await
            .expect("the connection is over");
        assert!(answer.len() < LENGTH, "{}", answer.len());
    }
}
