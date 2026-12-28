//! Session initiation: turning a stored pairing into one authorised WebSocket.
//!
//! An access token is valid **one time**. If the server retired it in the reply that
//! carries the replacement, a lost reply would end the pairing, so there are two requests:
//!
//! ```text
//!   communication client                         communication server
//!   ────────────────────                         ────────────────────
//!   POST /v1/initiateSession ────────────────▶   a replacement is granted, *pending*;
//!     Bearer <accessToken>                       the presented token stays in force
//!     clientNodeId, serverNodeId,
//!     versions, protocols
//!                          ◀───────────────────  selectedS2MessageVersion,
//!   persist the replacement                      selectedCommunicationProtocol,
//!                                                accessToken (the replacement)
//!   POST /v1/confirmAccessToken ─────────────▶   within 15 s: the replacement is in force
//!     Bearer <the replacement>                   and the old token retired
//!   drop the old token     ◀───────────────────  websocketUrl, websocketToken
//!
//!   wss:// with Bearer <websocketToken>, once, inside 30 seconds
//! ```
//!
//! Presenting the replacement is the proof that the client stored it. A client that is
//! interrupted holds both tokens and tries each.

use alloc::string::String;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

use crate::types::{Duration, ProtocolVersion, Timestamp, WireProfile};

use super::{
    AccessToken, CommunicationProtocol, CommunicationToken, ConnectError, EndpointDescription,
    Fingerprint, NodeDescription, NodeId,
};

/// How long a communication token stays usable.
///
/// `s2-connect-common.yml/CommunicationToken`: "valid for maximum 30 seconds".
pub const COMMUNICATION_TOKEN_LIFETIME: Duration = Duration::from_secs(30);

/// How long a granted access token may wait to be confirmed.
///
/// `S2C §6. Activate new accessToken`: it is activated if "the token was generated not more
/// than **15 seconds** ago".
pub const PENDING_TOKEN_LIFETIME: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// Wire types — `s2-connect-session-init.yml`
// ---------------------------------------------------------------------------

/// The body of `POST /v1/initiateSession`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRequest {
    /// Who is asking.
    pub client_node_id: NodeId,
    /// Who it wants to talk to.
    pub server_node_id: NodeId,
    /// **S2 JSON** message versions the client speaks, newest first.
    pub supported_s2_message_versions: Vec<ProtocolVersion>,
    /// How it can carry them.
    #[serde(deserialize_with = "super::known_values")]
    pub supported_communication_protocols: Vec<CommunicationProtocol>,
    /// An updated description, when something about the node has changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_node_description: Option<NodeDescription>,
    /// An updated endpoint description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_endpoint_description: Option<EndpointDescription>,
}

/// The `200` body of `initiateSession`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionGrant {
    /// The transport the server chose.
    pub selected_communication_protocol: CommunicationProtocol,
    /// The S2 JSON message version the server chose from the client's list.
    ///
    /// This is the same string a bare-WebSocket `Handshake` negotiates, which is why a
    /// session opened through S2 Connect uses
    /// [`Negotiation::PreNegotiated`](crate::session::Negotiation::PreNegotiated) and
    /// must not send handshake messages at all.
    pub selected_s2_message_version: ProtocolVersion,
    /// The **replacement** access token, not yet in force.
    pub access_token: AccessToken,
    /// An updated description of the server's node.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_node_description: Option<NodeDescription>,
    /// An updated description of the server's endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_endpoint_description: Option<EndpointDescription>,
}

impl SessionGrant {
    /// The wire profile the chosen version selects, if this crate speaks it.
    #[must_use]
    pub fn profile(&self) -> Option<WireProfile> {
        // Through `ProtocolVersion`, not a literal comparison: `S2C` spells this version
        // `v1.0.0` and S2 JSON spells it `1.0.0`, and a server that follows its own
        // specification must not read as "a version this crate does not speak" (E25).
        self.selected_s2_message_version.wire_profile()
    }
}

/// The `200` body of `confirmAccessToken`: where to connect, and with what.
///
/// `S2C-OAS session-init/WebSocketCommunicationDetails`. The discriminator is
/// `communicationProtocol`; there is one variant today.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "communicationProtocol")]
#[non_exhaustive]
pub enum CommunicationDetails {
    /// A WebSocket.
    WebSocket {
        /// Where to connect. `wss://`, always.
        #[serde(rename = "websocketUrl")]
        websocket_url: String,
        /// The bearer for that one connection.
        ///
        /// The prose calls this `commToken` and the schema calls it `websocketToken`
        /// (erratum E9); they are the same thing.
        #[serde(rename = "websocketToken")]
        websocket_token: CommunicationToken,
    },
}

/// Why a session could not be initiated.
/// `S2C-OAS session-init/CommunicationDetailsErrorMessage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SessionErrorMessage {
    /// No S2 JSON message version in common.
    IncompatibleS2MessageVersions,
    /// No transport in common.
    IncompatibleCommunicationProtocols,
    /// The pairing is gone; a human must pair the devices again.
    NoLongerPaired,
    /// The body was not understood.
    ParsingError,
    /// Anything else.
    Other,
}

/// The `400` body of `initiateSession`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRefused {
    /// Which of the enumerated reasons.
    pub error_message: SessionErrorMessage,
    /// Free text, for a log.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_info: Option<String>,
}

/// The body of `POST /v1/unpair`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnpairRequest {
    /// Who is asking.
    pub client_node_id: NodeId,
    /// Who to forget.
    pub server_node_id: NodeId,
}

/// A grant with the clock attached: what a driver needs to connect.
#[derive(Debug, Clone)]
pub struct SessionCredentials {
    /// Where to connect.
    pub websocket_url: String,
    /// What to put in `Authorization: Bearer …`.
    pub websocket_token: CommunicationToken,
    /// The S2 JSON message version both sides settled on.
    pub profile: Option<WireProfile>,
    /// When it was issued.
    pub issued: Timestamp,
    /// The server's node, when it sent an updated description.
    pub server_node_description: Option<NodeDescription>,
    /// The server's endpoint, likewise.
    pub server_endpoint_description: Option<EndpointDescription>,
}

impl SessionCredentials {
    /// The moment after which the token will be refused.
    #[must_use]
    pub fn expires(&self) -> Timestamp {
        self.issued
            .checked_add(COMMUNICATION_TOKEN_LIFETIME)
            .unwrap_or(self.issued)
    }

    /// Whether the thirty seconds have run out. A server's answer to an expired token
    /// looks like its answer to a wrong one, so ask before dialling.
    #[must_use]
    pub fn is_expired(&self, now: Timestamp) -> bool {
        now >= self.expires()
    }
}

// ---------------------------------------------------------------------------
// The client
// ---------------------------------------------------------------------------

/// The access tokens a communication client holds, the one to try first in front.
///
/// Usually one. `S2C §Interruption of the process`: a client whose confirmation went
/// unanswered "has (at least) two `accessToken`s in its list, and does not know for certain
/// which one is activate at the communication server. It should try all the accessTokens
/// sequentially."
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClientTokens(Vec<AccessToken>);

impl ClientTokens {
    /// How many are kept. The token granted and the one it was granted for are never the
    /// ones dropped, and one of those two is the token in force.
    pub const MAX: usize = 4;

    /// The token pairing produced.
    #[must_use]
    pub fn new(token: AccessToken) -> Self {
        Self(alloc::vec![token])
    }

    /// Every token, in the order to try them.
    pub fn iter(&self) -> impl Iterator<Item = &AccessToken> {
        self.0.iter()
    }

    /// How many are held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether there is none, which means the pairing is gone.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The list after the server took `accepted` and granted `granted`.
    fn after_grant(&self, granted: &AccessToken, accepted: &AccessToken) -> Self {
        let older = self
            .iter()
            .filter(|t| !t.verify(granted) && !t.verify(accepted));
        Self(
            [granted, accepted]
                .into_iter()
                .chain(older)
                .take(Self::MAX)
                .cloned()
                .collect(),
        )
    }
}

/// Everything a communication client must remember about one pairing: where the server is,
/// how to recognise it, and what opens the door.
///
/// This is the record to persist. It holds secrets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Peer {
    /// This node.
    pub local: NodeId,
    /// The communication server's node.
    pub remote: NodeId,
    /// The base URL of the server's session-initiation API.
    pub initiate_session_url: String,
    /// The server's CA, for a server in a LAN. `None` means the public PKI.
    pub pin: Option<Fingerprint>,
    /// What to present.
    pub tokens: ClientTokens,
}

// There is one for each pairing, so its size does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
enum Phase {
    Idle,
    /// `initiateSession` is under way with this token.
    Requested(AccessToken),
    /// The grant is persisted; `confirmAccessToken` is under way.
    Granted(SessionGrant),
}

/// The communication client's half of session initiation.
///
/// ```
/// use s2_kit::connect::proto::{AccessToken, ClientTokens, NodeId, Peer, SessionInitClient};
///
/// let mut client = SessionInitClient::new(Peer {
///     local: NodeId::parse("rm-1")?,
///     remote: NodeId::parse("cem-1")?,
///     initiate_session_url: "https://hub.local/".into(),
///     pin: None,
///     tokens: ClientTokens::new(AccessToken::from_entropy(&[1; 32])),
/// });
///
/// let (bearer, body) = client.initiate()?;
/// assert_eq!(body.client_node_id.to_string(), "rm-1");
/// # let _ = bearer;
/// # Ok::<(), Box<dyn core::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct SessionInitClient {
    peer: Peer,
    s2_message_versions: Vec<ProtocolVersion>,
    description: Option<(NodeDescription, EndpointDescription)>,
    phase: Phase,
    /// How many tokens this initiation has seen refused.
    refused: usize,
    insecure_websocket: bool,
}

impl SessionInitClient {
    /// A client for one pairing.
    #[must_use]
    pub fn new(peer: Peer) -> Self {
        Self {
            peer,
            s2_message_versions: super::pairing::default_versions(),
            description: None,
            phase: Phase::Idle,
            refused: 0,
            insecure_websocket: false,
        }
    }

    /// Accept a plaintext `ws://` `websocketUrl`, for a loopback test and nothing else.
    ///
    /// `S2C §Encrypted connection`: "S2 **MUST NOT** be sent over unencrypted channels."
    #[must_use]
    pub fn allowing_insecure_websocket(mut self) -> Self {
        self.insecure_websocket = true;
        self
    }

    /// Offer a different set of S2 JSON message versions, newest first.
    #[must_use]
    pub fn with_s2_message_versions(mut self, versions: Vec<ProtocolVersion>) -> Self {
        self.s2_message_versions = versions;
        self
    }

    /// Tell the server what this node and endpoint are now, with every initiation.
    #[must_use]
    pub fn with_description(
        mut self,
        node: NodeDescription,
        endpoint: EndpointDescription,
    ) -> Self {
        self.description = Some((node, endpoint));
        self
    }

    /// Start an initiation: the bearer and the body of `initiateSession`.
    ///
    /// Allowed at any time. Whatever was under way is given up, which costs nothing: the
    /// tokens held always include one the server takes.
    pub fn initiate(&mut self) -> Result<(AccessToken, SessionRequest), ConnectError> {
        self.refused = 0;
        self.request()
    }

    /// Handle a `401` on `initiateSession`: the same request with the next token.
    ///
    /// [`ConnectError::NotPaired`] when none is left. The pairing is gone, and only a
    /// person can make another.
    pub fn unauthorized(&mut self) -> Result<(AccessToken, SessionRequest), ConnectError> {
        self.refused += 1;
        self.request()
    }

    fn request(&mut self) -> Result<(AccessToken, SessionRequest), ConnectError> {
        self.phase = Phase::Idle;
        let token = self
            .peer
            .tokens
            .iter()
            .nth(self.refused)
            .cloned()
            .ok_or(ConnectError::NotPaired)?;
        self.phase = Phase::Requested(token.clone());
        let (node, endpoint) = self.description.clone().unzip();
        Ok((
            token,
            SessionRequest {
                client_node_id: self.peer.local,
                server_node_id: self.peer.remote,
                supported_s2_message_versions: self.s2_message_versions.clone(),
                supported_communication_protocols: alloc::vec![CommunicationProtocol::WebSocket],
                client_node_description: node,
                client_endpoint_description: endpoint,
            },
        ))
    }

    /// Take the grant, persist the replacement token, and return the bearer of
    /// `confirmAccessToken`, which is the replacement itself.
    ///
    /// Presenting that bearer tells the server the token is stored, so there is no way to
    /// it but through `persist`. `S2C §4. Store pending accessToken`: "If the client is not
    /// able to persist the pending `accessToken` … the client does not proceed with the
    /// process." When `persist` fails, the tokens are as they were.
    pub fn accept<E: From<ConnectError>>(
        &mut self,
        grant: SessionGrant,
        persist: impl FnOnce(&Peer) -> Result<(), E>,
    ) -> Result<AccessToken, E> {
        let Phase::Requested(accepted) = core::mem::replace(&mut self.phase, Phase::Idle) else {
            return Err(ConnectError::OutOfOrder {
                got: "a session grant",
                expected: "initiateSession",
            }
            .into());
        };
        if !self
            .s2_message_versions
            .iter()
            .any(|v| v.matches(&grant.selected_s2_message_version))
        {
            return Err(ConnectError::NoOverlap("S2 message version").into());
        }
        let bearer = grant.access_token.clone();
        let tokens = self.peer.tokens.after_grant(&bearer, &accepted);
        let before = core::mem::replace(&mut self.peer.tokens, tokens);
        if let Err(e) = persist(&self.peer) {
            self.peer.tokens = before;
            return Err(e);
        }
        self.phase = Phase::Granted(grant);
        Ok(bearer)
    }

    /// Take the communication details the confirmation returned, and drop the old tokens:
    /// the server has just shown that it activated the new one. Persist
    /// [`peer`](Self::peer) again, whatever this returns.
    pub fn connected(
        &mut self,
        details: CommunicationDetails,
        now: Timestamp,
    ) -> Result<SessionCredentials, ConnectError> {
        let Phase::Granted(grant) = core::mem::replace(&mut self.phase, Phase::Idle) else {
            return Err(ConnectError::OutOfOrder {
                got: "communication details",
                expected: "a session grant",
            });
        };
        self.peer.tokens = ClientTokens::new(grant.access_token.clone());
        let CommunicationDetails::WebSocket {
            websocket_url,
            websocket_token,
        } = details;
        let secure = websocket_url
            .get(..6)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("wss://"));
        if !secure && !self.insecure_websocket {
            return Err(ConnectError::OutOfOrder {
                got: "a websocketUrl that is not wss://",
                expected: "an encrypted WebSocket (S2C §Encrypted connection)",
            });
        }
        Ok(SessionCredentials {
            websocket_url,
            websocket_token,
            profile: grant.profile(),
            issued: now,
            server_node_description: grant.server_node_description,
            server_endpoint_description: grant.server_endpoint_description,
        })
    }

    /// The body of `unpair`. Send it with each of the [`Peer`]'s tokens until one is
    /// accepted, then call [`forget`](Self::forget).
    #[must_use]
    pub fn unpair_request(&self) -> UnpairRequest {
        UnpairRequest {
            client_node_id: self.peer.local,
            server_node_id: self.peer.remote,
        }
    }

    /// Drop the tokens: the pairing is over, here and at the server.
    pub fn forget(&mut self) {
        self.peer.tokens = ClientTokens::default();
        self.phase = Phase::Idle;
    }

    /// The pairing, as it is to be persisted.
    #[must_use]
    pub fn peer(&self) -> &Peer {
        &self.peer
    }
}

// ---------------------------------------------------------------------------
// The server
// ---------------------------------------------------------------------------

/// The access tokens a communication server holds for one pairing: the one in force, and
/// the replacements granted and not yet confirmed.
///
/// Persist it with the pairing after every change. Pending tokens are part of it, so a
/// confirmation that arrives after a restart is still honoured.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerTokens {
    active: AccessToken,
    /// Oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<PendingToken>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingToken {
    token: AccessToken,
    granted: Timestamp,
}

impl PendingToken {
    fn is_live(&self, now: Timestamp) -> bool {
        now.saturating_duration_since(self.granted) <= PENDING_TOKEN_LIFETIME
    }
}

impl ServerTokens {
    /// The most replacements awaiting confirmation. The oldest is dropped for a new one;
    /// the token in force never is.
    pub const MAX_PENDING: usize = 3;

    /// The token pairing produced, in force.
    #[must_use]
    pub fn new(active: AccessToken) -> Self {
        Self {
            active,
            pending: Vec::new(),
        }
    }

    /// Whether this is the token in force, which authenticates `initiateSession` and
    /// `unpair`.
    ///
    /// A pending one does not. `S2C §Interruption of the process` lets a client drop every
    /// other token once one is accepted, and this one is about to expire.
    #[must_use]
    pub fn is_active(&self, presented: &AccessToken) -> bool {
        self.active.verify(presented)
    }

    /// Whether this is a replacement that can be confirmed at `now`.
    #[must_use]
    pub fn is_pending(&self, presented: &AccessToken, now: Timestamp) -> bool {
        // Every entry is examined, so the time taken does not say which one matched.
        self.pending.iter().fold(false, |found, pending| {
            (pending.token.verify(presented) && pending.is_live(now)) | found
        })
    }

    fn grant(&mut self, token: AccessToken, now: Timestamp) {
        self.pending.retain(|pending| pending.is_live(now));
        if self.pending.len() >= Self::MAX_PENDING {
            self.pending.remove(0);
        }
        self.pending.push(PendingToken {
            token,
            granted: now,
        });
    }

    /// Put a replacement in force. It retires every other token.
    fn confirm(&mut self, presented: &AccessToken, now: Timestamp) -> Result<(), ConnectError> {
        if !self.is_pending(presented, now) {
            return Err(ConnectError::NotPaired);
        }
        *self = Self::new(presented.clone());
        Ok(())
    }
}

/// The communication server's half of session initiation.
///
/// It keeps nothing between requests: the caller looks the pairing up, passes its
/// [`ServerTokens`], and stores them **before** answering. `S2C §6`: a server that cannot
/// "must not accept the session and responds with an error code 500".
#[derive(Debug, Clone)]
pub struct SessionInitServer {
    websocket_url: String,
    s2_message_versions: Vec<ProtocolVersion>,
}

impl SessionInitServer {
    /// A server whose S2 WebSocket is at `websocket_url`.
    #[must_use]
    pub fn new(websocket_url: impl Into<String>) -> Self {
        Self {
            websocket_url: websocket_url.into(),
            s2_message_versions: super::pairing::default_versions(),
        }
    }

    /// Offer a different set of S2 JSON message versions, newest first.
    #[must_use]
    pub fn with_s2_message_versions(mut self, versions: Vec<ProtocolVersion>) -> Self {
        self.s2_message_versions = versions;
        self
    }

    /// Handle `initiateSession` for the pairing of the two nodes the request names,
    /// granting a replacement token made from `token_entropy`.
    ///
    /// # Errors
    ///
    /// [`ConnectError::NotPaired`] is a `401`; [`ConnectError::SessionRefused`] is a `400`
    /// with that body.
    pub fn initiate_session(
        &self,
        tokens: &mut ServerTokens,
        bearer: &AccessToken,
        request: &SessionRequest,
        token_entropy: &[u8; 32],
        now: Timestamp,
    ) -> Result<SessionGrant, ConnectError> {
        if !tokens.is_active(bearer) {
            return Err(ConnectError::NotPaired);
        }
        if !request
            .supported_communication_protocols
            .contains(&CommunicationProtocol::WebSocket)
        {
            return Err(refused(
                SessionErrorMessage::IncompatibleCommunicationProtocols,
            ));
        }
        // The client's list is newest first; take the first we also speak.
        let version = request
            .supported_s2_message_versions
            .iter()
            .find(|v| self.s2_message_versions.iter().any(|ours| ours.matches(v)))
            .cloned()
            .ok_or_else(|| refused(SessionErrorMessage::IncompatibleS2MessageVersions))?;

        let replacement = AccessToken::from_entropy(token_entropy);
        tokens.grant(replacement.clone(), now);
        Ok(SessionGrant {
            selected_communication_protocol: CommunicationProtocol::WebSocket,
            selected_s2_message_version: version,
            access_token: replacement,
            server_node_description: None,
            server_endpoint_description: None,
        })
    }

    /// Handle `confirmAccessToken`, putting the bearer in force and minting the
    /// communication token of one WebSocket from `token_entropy`.
    ///
    /// # Errors
    ///
    /// [`ConnectError::NotPaired`], a `401`, for anything but a token granted within
    /// [`PENDING_TOKEN_LIFETIME`]. The token in force keeps working.
    pub fn confirm_access_token(
        &self,
        tokens: &mut ServerTokens,
        bearer: &AccessToken,
        token_entropy: &[u8; 32],
        now: Timestamp,
    ) -> Result<CommunicationDetails, ConnectError> {
        tokens.confirm(bearer, now)?;
        Ok(CommunicationDetails::WebSocket {
            websocket_url: self.websocket_url.clone(),
            websocket_token: CommunicationToken::from_entropy(token_entropy),
        })
    }
}

fn refused(message: SessionErrorMessage) -> ConnectError {
    ConnectError::SessionRefused(SessionRefused {
        error_message: message,
        additional_info: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString as _;

    fn t(secs: i64) -> Timestamp {
        Timestamp::from_unix(1_700_000_000 + secs, 0)
    }

    fn token(seed: u8) -> AccessToken {
        AccessToken::from_entropy(&[seed; 32])
    }

    fn pair() -> (SessionInitClient, SessionInitServer, ServerTokens) {
        let client = SessionInitClient::new(Peer {
            local: NodeId::parse("rm-1").unwrap(),
            remote: NodeId::parse("cem-1").unwrap(),
            initiate_session_url: "https://cem.example.com/".into(),
            pin: None,
            tokens: ClientTokens::new(token(1)),
        });
        let server = SessionInitServer::new("wss://cem.example.com/s2");
        (client, server, ServerTokens::new(token(1)))
    }

    /// `persist` for a disk that works.
    #[allow(clippy::unnecessary_wraps)]
    fn stored(_: &Peer) -> Result<(), ConnectError> {
        Ok(())
    }

    /// One whole initiation at `at`; `seed` makes the tokens.
    fn run(
        client: &mut SessionInitClient,
        server: &SessionInitServer,
        tokens: &mut ServerTokens,
        seed: u8,
        at: Timestamp,
    ) -> Result<SessionCredentials, ConnectError> {
        let (mut bearer, mut request) = client.initiate()?;
        let grant = loop {
            match server.initiate_session(tokens, &bearer, &request, &[seed; 32], at) {
                Err(ConnectError::NotPaired) => (bearer, request) = client.unauthorized()?,
                other => break other?,
            }
        };
        let bearer = client.accept(grant, stored)?;
        let details = server.confirm_access_token(tokens, &bearer, &[seed; 32], at)?;
        client.connected(details, at)
    }

    /// The same, up to and including the grant.
    fn granted(
        client: &mut SessionInitClient,
        server: &SessionInitServer,
        tokens: &mut ServerTokens,
        seed: u8,
        at: Timestamp,
    ) -> AccessToken {
        let (bearer, request) = client.initiate().unwrap();
        let grant = server
            .initiate_session(tokens, &bearer, &request, &[seed; 32], at)
            .unwrap();
        client.accept(grant, stored).unwrap()
    }

    #[test]
    fn a_stored_record_never_prints_its_tokens() {
        let now = Timestamp::from_unix(0, 0);
        let mut tokens = ServerTokens::new(AccessToken::new("in-force"));
        tokens.grant(AccessToken::new("awaited"), now);
        let peer = Peer {
            local: NodeId::parse("rm-1").unwrap(),
            remote: NodeId::parse("cem-1").unwrap(),
            initiate_session_url: "https://hub.local/".into(),
            pin: None,
            tokens: ClientTokens::new(AccessToken::new("in-force")),
        };
        let printed = alloc::format!("{tokens:?} {peer:?}");
        assert!(printed.contains("granted") && printed.contains("cem-1"));
        assert!(
            !printed.contains("in-force") && !printed.contains("awaited"),
            "{printed}"
        );
    }

    #[test]
    fn a_session_is_initiated_and_the_token_rotates() {
        let (mut client, server, mut tokens) = pair();
        for (seed, at) in [(2, 0), (3, 60), (4, 120)] {
            let creds = run(&mut client, &server, &mut tokens, seed, t(at)).unwrap();
            assert_eq!(creds.websocket_url, "wss://cem.example.com/s2");
            assert_eq!(creds.profile, Some(WireProfile::V1_0_0));
            assert_eq!(creds.expires(), t(at + 30));
            assert!(!creds.is_expired(t(at + 29)) && creds.is_expired(t(at + 30)));
            assert_eq!(client.peer().tokens.len(), 1);
            assert!(tokens.is_active(&token(seed)));
            assert!(!tokens.is_active(&token(seed - 1)), "used once");
        }
    }

    #[test]
    fn a_grant_that_is_not_persisted_is_not_confirmed() {
        let (mut client, server, mut tokens) = pair();
        let (bearer, request) = client.initiate().unwrap();
        let grant = server
            .initiate_session(&mut tokens, &bearer, &request, &[2; 32], t(0))
            .unwrap();
        let mut offered = 0;
        let full_disk = client.accept(grant, |peer: &Peer| {
            offered = peer.tokens.len();
            Err(ConnectError::Internal)
        });
        assert!(matches!(full_disk, Err(ConnectError::Internal)));
        assert_eq!(offered, 2, "the new token beside the old one");
        assert_eq!(client.peer().tokens.len(), 1, "as it is on the disk");
        assert!(run(&mut client, &server, &mut tokens, 3, t(1)).is_ok());
    }

    #[test]
    fn any_lost_message_leaves_a_token_that_works() {
        // The grant is lost.
        let (mut client, server, mut tokens) = pair();
        let (bearer, request) = client.initiate().unwrap();
        server
            .initiate_session(&mut tokens, &bearer, &request, &[2; 32], t(0))
            .unwrap();
        run(&mut client, &server, &mut tokens, 3, t(1)).unwrap();

        // The confirmation is lost on the way there, once and again.
        granted(&mut client, &server, &mut tokens, 4, t(2));
        assert_eq!(client.peer().tokens.len(), 2);
        run(&mut client, &server, &mut tokens, 5, t(3)).unwrap();

        // Its answer is lost on the way back, and so is the next confirmation, later than
        // any grant lives.
        let bearer = granted(&mut client, &server, &mut tokens, 6, t(4));
        server
            .confirm_access_token(&mut tokens, &bearer, &[6; 32], t(4))
            .unwrap();
        granted(&mut client, &server, &mut tokens, 7, t(100));
        assert!(
            client.peer().tokens.iter().any(|t| tokens.is_active(t)),
            "the server's token is still in the list"
        );
        run(&mut client, &server, &mut tokens, 8, t(200)).unwrap();
        assert_eq!(client.peer().tokens.len(), 1);
    }

    #[test]
    fn the_token_the_server_took_is_never_dropped() {
        let (mut client, server, mut tokens) = pair();
        for seed in 2..12 {
            // Every confirmation is lost. The grants expire, so the first token stays the
            // one in force, behind a growing list of others.
            let at = t(i64::from(seed) * 60);
            let (mut bearer, mut request) = client.initiate().unwrap();
            let grant = loop {
                let answer =
                    server.initiate_session(&mut tokens, &bearer, &request, &[seed; 32], at);
                if let Ok(grant) = answer {
                    break grant;
                }
                (bearer, request) = client.unauthorized().unwrap();
            };
            client.accept(grant, stored).unwrap();
            assert!(client.peer().tokens.len() <= ClientTokens::MAX);
        }
        assert!(run(&mut client, &server, &mut tokens, 50, t(10_000)).is_ok());
    }

    #[test]
    fn a_client_no_token_of_which_works_concludes_it_is_unpaired() {
        let (mut client, server, mut tokens) = pair();
        granted(&mut client, &server, &mut tokens, 2, t(0));
        let mut stranger = ServerTokens::new(token(99));
        assert!(matches!(
            run(&mut client, &server, &mut stranger, 3, t(0)),
            Err(ConnectError::NotPaired)
        ));
        // Which is not a dead end: each initiation tries them all again.
        assert!(run(&mut client, &server, &mut tokens, 4, t(1)).is_ok());
    }

    #[test]
    fn an_initiation_can_be_given_up_at_any_point() {
        let (mut client, server, mut tokens) = pair();
        client.initiate().unwrap();
        granted(&mut client, &server, &mut tokens, 2, t(0));
        assert!(run(&mut client, &server, &mut tokens, 3, t(1)).is_ok());
    }

    #[test]
    fn only_a_pending_token_confirms_and_only_the_active_one_initiates() {
        let (mut client, server, mut tokens) = pair();
        let replacement = granted(&mut client, &server, &mut tokens, 2, t(0));
        let confirm = |tokens: &mut ServerTokens, bearer: &AccessToken, at| {
            server.confirm_access_token(tokens, bearer, &[3; 32], at)
        };
        assert!(confirm(&mut tokens, &token(1), t(0)).is_err());
        let (_, request) = client.initiate().unwrap();
        assert!(matches!(
            server.initiate_session(&mut tokens, &replacement, &request, &[4; 32], t(0)),
            Err(ConnectError::NotPaired)
        ));
        // Later than fifteen seconds: refused, and the old token stays.
        assert!(confirm(&mut tokens.clone(), &replacement, t(16)).is_err());
        assert!(tokens.is_active(&token(1)));
        assert!(confirm(&mut tokens, &replacement, t(15)).is_ok());
        assert!(!tokens.is_active(&token(1)));
    }

    #[test]
    fn unconfirmed_grants_never_push_out_the_token_in_force() {
        let (mut client, server, mut tokens) = pair();
        let (bearer, request) = client.initiate().unwrap();
        for seed in 2..10 {
            server
                .initiate_session(&mut tokens, &bearer, &request, &[seed; 32], t(0))
                .unwrap();
        }
        assert_eq!(tokens.pending.len(), ServerTokens::MAX_PENDING);
        assert!(tokens.is_active(&bearer));
        assert!(tokens.is_pending(&token(9), t(0)));
    }

    #[test]
    fn both_sides_survive_a_restart_from_what_they_stored() {
        let (mut client, server, mut tokens) = pair();
        let bearer = granted(&mut client, &server, &mut tokens, 2, t(0));

        let disk = serde_json::to_string(&tokens).unwrap();
        let mut tokens: ServerTokens = serde_json::from_str(&disk).unwrap();
        assert!(
            server
                .confirm_access_token(&mut tokens, &bearer, &[3; 32], t(1))
                .is_ok(),
            "the grant outlived the process"
        );

        let disk = serde_json::to_string(client.peer()).unwrap();
        let mut client = SessionInitClient::new(serde_json::from_str(&disk).unwrap());
        assert!(run(&mut client, &server, &mut tokens, 4, t(2)).is_ok());
    }

    #[test]
    fn a_websocket_url_that_is_not_encrypted_is_refused() {
        let plaintext = SessionInitServer::new("ws://cem.example.com/s2");
        let (mut client, _, mut tokens) = pair();
        assert!(matches!(
            run(&mut client, &plaintext, &mut tokens, 2, t(0)),
            Err(ConnectError::OutOfOrder { .. })
        ));
        // The server activated the token all the same.
        assert!(client.peer().tokens.iter().any(|t| tokens.is_active(t)));
        let mut client = client.allowing_insecure_websocket();
        assert!(run(&mut client, &plaintext, &mut tokens, 3, t(0)).is_ok());
    }

    #[test]
    fn both_spellings_of_a_version_are_understood() {
        // `S2C` requires `v1.0.0`; deployed handshakes write `1.0.0` (erratum E25).
        for (offered, spoken) in [("1.0.0", "v1.0.0"), ("v1.0.0", "1.0.0")] {
            let (client, server, mut tokens) = pair();
            let mut client =
                client.with_s2_message_versions(alloc::vec![ProtocolVersion::new(offered)]);
            let server = server.with_s2_message_versions(alloc::vec![ProtocolVersion::new(spoken)]);
            let creds = run(&mut client, &server, &mut tokens, 2, t(0)).unwrap();
            assert_eq!(creds.profile, Some(WireProfile::V1_0_0));
        }
    }

    #[test]
    fn a_refusal_names_its_reason() {
        let reason = |result| match result {
            Err(ConnectError::SessionRefused(refused)) => refused.error_message,
            other => panic!("{other:?}"),
        };
        let (client, server, mut tokens) = pair();
        let mut client =
            client.with_s2_message_versions(alloc::vec![ProtocolVersion::new("9.9.9")]);
        let (bearer, mut request) = client.initiate().unwrap();
        assert_eq!(
            reason(server.initiate_session(&mut tokens, &bearer, &request, &[2; 32], t(0))),
            SessionErrorMessage::IncompatibleS2MessageVersions
        );
        request.supported_communication_protocols.clear();
        assert_eq!(
            reason(server.initiate_session(&mut tokens, &bearer, &request, &[2; 32], t(0))),
            SessionErrorMessage::IncompatibleCommunicationProtocols
        );
    }

    #[test]
    fn the_bodies_are_the_shape_the_openapi_defines() {
        let (mut client, server, mut tokens) = pair();
        let (bearer, request) = client.initiate().unwrap();
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["clientNodeId"], "rm-1".to_string());
        assert_eq!(json["serverNodeId"], "cem-1".to_string());
        assert_eq!(json["supportedS2MessageVersions"][0], "v1.0.0");
        assert_eq!(json["supportedCommunicationProtocols"][0], "WebSocket");
        assert!(json.get("clientNodeDescription").is_none());

        let grant = server
            .initiate_session(&mut tokens, &bearer, &request, &[2; 32], t(0))
            .unwrap();
        let json = serde_json::to_value(&grant).unwrap();
        for key in [
            "selectedCommunicationProtocol",
            "selectedS2MessageVersion",
            "accessToken",
        ] {
            assert!(json.get(key).is_some(), "missing required property {key}");
        }
        let bearer = client.accept(grant, stored).unwrap();
        let details = server
            .confirm_access_token(&mut tokens, &bearer, &[3; 32], t(0))
            .unwrap();
        let json = serde_json::to_value(&details).unwrap();
        assert_eq!(json["communicationProtocol"], "WebSocket");
        assert!(json.get("websocketUrl").is_some() && json.get("websocketToken").is_some());
    }
}
