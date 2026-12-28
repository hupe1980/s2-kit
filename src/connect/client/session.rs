//! Driving session initiation over HTTPS.

use alloc::vec::Vec;

use crate::connect::proto::{
    Backoff, ConnectError, EndpointDescription, NodeDescription, Peer, SessionCredentials,
    SessionInitClient, SessionRefused,
};
use crate::connect::tls::{TlsClient, TlsPolicy};
use crate::types::{ProtocolVersion, Timestamp};

use super::http::{BoxError, Error, Http, parse};

const INITIATE: &str = "initiateSession";
pub(super) const CONFIRM: &str = "confirmAccessToken";
const UNPAIR: &str = "unpair";

/// Turns a pairing into an authorised WebSocket, as often as needed.
///
/// Every initiation replaces the access token, and the replacement has to be on disk before
/// the server hears it was received. So [`initiate`](Self::initiate) takes the function
/// that puts it there.
///
/// ```no_run
/// use s2_kit::connect::client::Session;
/// use s2_kit::connect::proto::Peer;
/// use s2_kit::io::WebSocket;
///
/// # async fn run(path: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
/// let peer: Peer = serde_json::from_slice(&std::fs::read(path)?)?;
/// let mut session = Session::new(peer)?;
/// loop {
///     let credentials = session
///         .initiate(|peer| std::fs::write(path, serde_json::to_vec(peer)?))
///         .await;
///     match credentials {
///         Ok(credentials) => {
///             let socket = WebSocket::connect_with_policy(
///                 &credentials.websocket_url,
///                 Some(credentials.websocket_token.as_str()),
///                 &session.policy(),
///             )
///             .await?;
///             // Drive an `RmSession` over it until it ends.
///             # let _ = socket;
///         }
///         Err(e) if e.is_transient() => tokio::time::sleep(session.backoff()).await,
///         Err(e) => return Err(e.into()),
///     }
/// }
/// # }
/// ```
///
/// (A file that must survive a power cut is written beside the old one, synced and
/// renamed.)
#[derive(Debug)]
pub struct Session {
    http: Http,
    machine: SessionInitClient,
    backoff: Backoff,
    failures: u32,
}

impl Session {
    /// How long a single request may take: well inside the thirty seconds a communication
    /// token lives.
    pub const REQUEST_TIMEOUT: core::time::Duration = core::time::Duration::from_secs(10);

    /// The client side of one pairing.
    pub fn new(peer: Peer) -> Result<Self, Error> {
        Ok(Self {
            http: Http::new(
                &peer.initiate_session_url,
                TlsClient::new(&peer.policy())?,
                Self::REQUEST_TIMEOUT,
            )?,
            machine: SessionInitClient::new(peer),
            backoff: Backoff::default(),
            failures: 0,
        })
    }

    /// Offer a different set of S2 JSON message versions, newest first.
    #[must_use]
    pub fn with_s2_message_versions(mut self, versions: Vec<ProtocolVersion>) -> Self {
        self.machine = self.machine.with_s2_message_versions(versions);
        self
    }

    /// Tell the server what this node is now, after a firmware update or a new name.
    #[must_use]
    pub fn with_description(
        mut self,
        node: NodeDescription,
        endpoint: EndpointDescription,
    ) -> Self {
        self.machine = self.machine.with_description(node, endpoint);
        self
    }

    /// The pairing, with the tokens in their present state.
    #[must_use]
    pub fn peer(&self) -> &Peer {
        self.machine.peer()
    }

    /// The TLS policy for the WebSocket.
    #[must_use]
    pub fn policy(&self) -> TlsPolicy {
        self.peer().policy()
    }

    /// Ask for a connection, trying every token held.
    ///
    /// `persist` must have written the record when it returns `Ok`. It is called before the
    /// new token is confirmed, and again to drop the old one; if the first fails nothing
    /// has changed, and that is [`Error::Store`].
    ///
    /// After an error, wait for [`backoff`](Self::backoff) and try again if
    /// [`Error::is_transient`]. If [`Error::is_unpaired`], the server has forgotten this
    /// node: remove the record.
    pub async fn initiate<E: Into<BoxError>>(
        &mut self,
        mut persist: impl FnMut(&Peer) -> Result<(), E>,
    ) -> Result<SessionCredentials, Error> {
        let (mut bearer, mut request) = self.machine.initiate()?;
        let grant = loop {
            let answer = self
                .http
                .post(INITIATE, Some(bearer.as_str()), Some(&request))
                .await;
            match answer.map_err(refusal) {
                Ok(answer) => break parse(INITIATE, &answer)?,
                Err(Error::Http { status, .. }) if status.is_unauthorized() => {
                    crate::trace::event!(warn, "an access token was refused");
                    (bearer, request) = self.machine.unauthorized()?;
                }
                Err(e) => {
                    if e.is_unpaired() {
                        self.machine.forget();
                    }
                    return Err(e);
                }
            }
        };
        let bearer = self.machine.accept(grant, |peer| {
            persist(peer).map_err(|e| Error::Store(e.into()))
        })?;
        // Before asking, so that the token never lives longer here than at the server.
        let issued = Timestamp::now();
        let answer = self
            .http
            .post(CONFIRM, Some(bearer.as_str()), None::<&()>)
            .await?;
        let credentials = self.machine.connected(parse(CONFIRM, &answer)?, issued);
        if persist(self.machine.peer()).is_err() {
            // The list on disk still has the token in force, and is tidied next time.
            crate::trace::event!(warn, "could not persist the retirement of an old token");
        }
        let credentials = credentials?;
        self.failures = 0;
        crate::trace::event!(info, url = %credentials.websocket_url, "session initiated");
        Ok(credentials)
    }

    /// End the pairing, telling the server.
    ///
    /// The tokens are forgotten once the server has accepted one, or refused them all.
    /// After any other error they are kept, so that this can be tried again; a client that
    /// forgot them would leave the server believing in the pairing. On success, remove the
    /// record and close the WebSocket.
    pub async fn unpair(&mut self) -> Result<(), Error> {
        let request = self.machine.unpair_request();
        for token in self.machine.peer().tokens.iter() {
            match self
                .http
                .post(UNPAIR, Some(token.as_str()), Some(&request))
                .await
            {
                Ok(_) => break,
                Err(Error::Http { status, .. }) if status.is_unauthorized() => {}
                Err(e) => return Err(e),
            }
        }
        self.machine.forget();
        Ok(())
    }

    /// How long to wait after a failure, longer each time until a session is initiated.
    ///
    /// `S2C §Reconnection strategy`: `delay_n = random(0, min(600 s, 2 s × 2^n))`.
    pub fn backoff(&mut self) -> core::time::Duration {
        let delay = self.backoff.delay_with(self.failures);
        self.failures = self.failures.saturating_add(1);
        delay.into()
    }
}

/// A `400` that names its reason.
fn refusal(error: Error) -> Error {
    if let Error::Http {
        status,
        detail: Some(detail),
        ..
    } = &error
        && status.0 == 400
        && let Ok(refused) = serde_json::from_str::<SessionRefused>(detail)
    {
        return ConnectError::SessionRefused(refused).into();
    }
    error
}
