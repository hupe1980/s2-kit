//! One S2 Connect endpoint: pairing, token rotation and open connections.

use alloc::boxed::Box;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::connect::proto::{
    AccessToken, COMMUNICATION_TOKEN_LIFETIME, CancelPreparePairing, CommunicationDetails,
    CommunicationServer, CommunicationToken, ConnectError, ConnectionDetails,
    ConnectionDetailsPost, ConnectionDetailsRequest, Deployment, EndpointDescription,
    FinalizePairing, Fingerprint, HmacBinding, NodeDescription, NodeId, Pairing, PairingAccepted,
    PairingEntropy, PairingErrorMessage, PairingRefused, PairingRequest, PairingServer, Peer,
    PreparePairing, Role, SessionErrorMessage, SessionGrant, SessionInitServer, SessionRefused,
    SessionRequest, UnpairRequest, WaitAction,
};
use crate::types::{ProtocolVersion, Timestamp};

use super::longpoll::{LongPoll, WaitingNode};
use super::store::{Access, PairedNode, PairingKey, Store, StoreError};

/// Something an endpoint did because a peer asked.
#[derive(Debug, Clone)]
#[non_exhaustive]
#[allow(clippy::large_enum_variant)] // handed over once, never collected
pub enum Event {
    /// A peer paired with one of our nodes, and the pairing is saved.
    ///
    /// When [`PairedNode::peer`] is there, it is this side that connects.
    Paired {
        /// The new pairing.
        pairing: PairedNode,
        /// The pairings it ended: "A RM can only be paired with one CEM at a time." A CEM
        /// we connect to does not know yet; tell it with
        /// [`client::Session::unpair`](crate::connect::client::Session::unpair).
        displaced: Vec<PairedNode>,
    },
    /// A peer ended its pairing, which is removed.
    Unpaired(PairingKey),
    /// A user started pairing on the client side, so this may be the moment to show the
    /// pairing code. **Unauthenticated**, and nothing need follow.
    PreparePairing(PreparePairing),
    /// They changed their mind. Unauthenticated as well.
    CancelPreparePairing(CancelPreparePairing),
}

/// The server side of S2 Connect for the nodes in a [`Store`].
///
/// ```no_run
/// use std::sync::Arc;
/// use s2_kit::connect::proto::{CommunicationServer, EndpointDescription};
/// use s2_kit::connect::server::{Endpoint, LocalSubnets, Store, lan_router};
/// use s2_kit::connect::tls::LanCa;
///
/// # fn run(store: Arc<dyn Store>, ca: LanCa) -> Result<(), Box<dyn std::error::Error>> {
/// let identity = ca.issue(["hub.local"])?;
/// let endpoint = Arc::new(
///     Endpoint::lan(store, EndpointDescription::default(), identity.leaf)
///         .with_communication_server(CommunicationServer {
///             initiate_session_url: "https://hub.local/".into(),
///             websocket_url: "wss://hub.local/s2".into(),
///             ca: identity.ca,
///         })
///         .on_event(|event| println!("{event:?}")),
/// );
/// let app = lan_router(endpoint, LocalSubnets::detect()?);
/// # let _ = app;
/// # Ok(())
/// # }
/// ```
pub struct Endpoint {
    store: Arc<dyn Store>,
    description: EndpointDescription,
    binding: HmacBinding,
    communication: Option<CommunicationServer>,
    s2_message_versions: Option<Vec<ProtocolVersion>>,
    pub(super) long_poll: LongPoll,
    pub(super) max_message_bytes: usize,
    clock: fn() -> Timestamp,
    on_event: Option<Box<dyn Fn(Event) + Send + Sync>>,
    /// One lock for everything that changes together, held across the store's writes and
    /// never across an `await`. A token cannot be rotated twice, and a connection cannot
    /// outlive its pairing, whatever order requests arrive in.
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    pairing: PairingServer,
    /// Communication tokens not used yet: one for each pairing at most.
    issued: Vec<Issued>,
    live: Vec<Live>,
    next_id: u64,
}

#[derive(Debug)]
struct Issued {
    key: PairingKey,
    token: CommunicationToken,
    at: Timestamp,
}

#[derive(Debug)]
struct Live {
    key: PairingKey,
    id: u64,
    end: tokio::sync::watch::Sender<bool>,
}

impl State {
    /// End a pairing's connections, and void the token of one not opened yet.
    fn end(&mut self, key: PairingKey) {
        self.issued.retain(|issued| issued.key != key);
        self.live.retain(|live| {
            if live.key == key {
                live.end.send_replace(true);
            }
            live.key != key
        });
    }
}

impl core::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Endpoint")
            .field("description", &self.description)
            .field("binding", &self.binding)
            .field("communication", &self.communication)
            .finish_non_exhaustive()
    }
}

/// Building.
impl Endpoint {
    /// An endpoint in a LAN, serving the certificate whose fingerprint is `leaf`.
    #[must_use]
    pub fn lan(store: Arc<dyn Store>, description: EndpointDescription, leaf: Fingerprint) -> Self {
        Self::new(store, description, Deployment::Lan, leaf.binding())
    }

    /// An endpoint on the public internet, reached by `domain`: "including subdomains,
    /// without protocol or trailing slashes".
    #[must_use]
    pub fn wan(
        store: Arc<dyn Store>,
        description: EndpointDescription,
        domain: impl AsRef<str>,
    ) -> Self {
        // Lower case, as a client's URL parser makes it.
        let domain = domain.as_ref().to_ascii_lowercase();
        Self::new(
            store,
            description,
            Deployment::Wan,
            HmacBinding::DomainName(domain),
        )
    }

    fn new(
        store: Arc<dyn Store>,
        mut description: EndpointDescription,
        deployment: Deployment,
        binding: HmacBinding,
    ) -> Self {
        // Peers decide by it which side is the communication server.
        description.deployment.get_or_insert(deployment);
        Self {
            state: Mutex::new(State {
                pairing: PairingServer::new(description.clone(), binding.clone()),
                issued: Vec::new(),
                live: Vec::new(),
                next_id: 0,
            }),
            store,
            description,
            binding,
            communication: None,
            s2_message_versions: None,
            long_poll: LongPoll::default(),
            max_message_bytes: crate::codec::DecodeOptions::DEFAULT_MAX_BYTES,
            clock: Timestamp::now,
            on_event: None,
        }
    }

    /// Accept S2 connections from paired peers. A Resource Manager in a LAN never needs
    /// this. Without it, a peer that would have to connect here is refused at pairing.
    #[must_use]
    pub fn with_communication_server(mut self, communication: CommunicationServer) -> Self {
        self.communication = Some(communication);
        self.rebuilt()
    }

    /// Offer a different set of S2 JSON message versions, newest first.
    #[must_use]
    pub fn with_s2_message_versions(mut self, versions: Vec<ProtocolVersion>) -> Self {
        self.s2_message_versions = Some(versions);
        self.rebuilt()
    }

    fn rebuilt(mut self) -> Self {
        let mut pairing = PairingServer::new(self.description.clone(), self.binding.clone());
        if let Some(communication) = &self.communication {
            pairing = pairing.with_communication_server(communication.clone());
        }
        if let Some(versions) = &self.s2_message_versions {
            pairing = pairing.with_s2_message_versions(versions.clone());
        }
        self.state
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .pairing = pairing;
        self
    }

    /// Hear about pairings made and ended. The handler runs inside the request that caused
    /// the event, so it should hand long work to a task.
    #[must_use]
    pub fn on_event(mut self, handler: impl Fn(Event) + Send + Sync + 'static) -> Self {
        self.on_event = Some(Box::new(handler));
        self
    }

    /// Buffer no WebSocket message larger than this. The default is the codec's own limit,
    /// [`DecodeOptions::DEFAULT_MAX_BYTES`](crate::codec::DecodeOptions::DEFAULT_MAX_BYTES).
    #[must_use]
    pub const fn with_max_message_bytes(mut self, bytes: usize) -> Self {
        self.max_message_bytes = bytes;
        self
    }

    /// Use another clock, for a test.
    #[must_use]
    pub fn with_clock(mut self, clock: fn() -> Timestamp) -> Self {
        self.clock = clock;
        self
    }
}

/// What the host does.
impl Endpoint {
    /// Store a pairing this side made as the pairing **client**, so its peer can connect
    /// here. It replaces and displaces others as a pairing made by a peer does, and is
    /// reported as [`Event::Paired`] too.
    ///
    /// Call it from
    /// [`client::Pairing::run_and_store`](crate::connect::client::Pairing::run_and_store).
    pub fn adopt(&self, pairing: Pairing) -> Result<(), StoreError> {
        let event = {
            let mut state = self.lock();
            let (pairing, displaced) = self.save_new(pairing)?;
            Self::paired(&mut state, pairing, displaced)
        };
        self.emit(event);
        Ok(())
    }

    /// Persist the rotated tokens of a pairing in which the peer is the communication
    /// server: for [`client::Session::initiate`](crate::connect::client::Session::initiate).
    ///
    /// # Errors
    ///
    /// Also when the pairing has been removed or replaced in the meantime.
    pub fn save_peer(&self, peer: &Peer) -> Result<(), StoreError> {
        let _state = self.lock();
        let key = PairingKey {
            local: peer.local,
            remote: peer.remote,
        };
        match self.store.pairing(key)? {
            Some(mut stored)
                if stored.peer().is_some_and(|old| {
                    old.initiate_session_url == peer.initiate_session_url && old.pin == peer.pin
                }) =>
            {
                stored.access = Access::Client(peer.clone());
                self.store.save(&stored)
            }
            _ => Err("the pairing is gone".into()),
        }
    }

    /// End a pairing from this side, and its open connections with it.
    ///
    /// A peer that connects here hears `NoLongerPaired` when it next tries. A peer that is
    /// the communication server has to be told: it is returned, for
    /// [`client::Session::unpair`](crate::connect::client::Session::unpair).
    ///
    /// `S2C §Unpairing by the communication server`: the server "**should**" first send a
    /// `SessionRequest` with `RECONNECT` over the open session, which is the host's.
    pub fn unpair(&self, key: PairingKey) -> Result<Option<Peer>, StoreError> {
        let mut state = self.lock();
        let Some(pairing) = self.store.pairing(key)? else {
            return Ok(None);
        };
        self.drop_pairing(&pairing)?;
        state.end(key);
        Ok(pairing.peer().cloned())
    }

    /// Open a connection with the communication token a client presents, or refuse it.
    ///
    /// The token is used up. The pairing's previous connection, if there is one, ends: the
    /// peer has given it up, or it would not be connecting again.
    ///
    /// [`websocket_router`](super::websocket_router) does this for you.
    #[must_use]
    pub fn accept_connection(self: &Arc<Self>, bearer: &str) -> Option<LiveSession> {
        let now = self.now();
        let mut state = self.lock();
        state.issued.retain(|issued| {
            now.saturating_duration_since(issued.at) < COMMUNICATION_TOKEN_LIFETIME
        });
        // Every entry is examined, so the time taken does not say which one matched.
        let index = state
            .issued
            .iter()
            .enumerate()
            .fold(None, |found, (i, issued)| {
                if issued.token.verify_str(bearer) {
                    Some(i)
                } else {
                    found
                }
            })?;
        let key = state.issued.swap_remove(index).key;
        // The host may have removed it from the store directly.
        let stored = self.store.pairing(key).map_err(internal).ok()??;
        if !matches!(stored.access, Access::Server(_)) {
            return None;
        }
        state.end(key);

        let id = state.next_id;
        state.next_id += 1;
        let (end, ended) = tokio::sync::watch::channel(false);
        state.live.push(Live { key, id, end });
        Some(LiveSession {
            key,
            id,
            ended,
            endpoint: Arc::downgrade(self),
        })
    }

    /// The pairings with an open connection.
    #[must_use]
    pub fn live_sessions(&self) -> Vec<PairingKey> {
        self.lock().live.iter().map(|live| live.key).collect()
    }

    /// The most nodes remembered from `waitForPairing`, which anyone in the subnet can call.
    pub const MAX_WAITING_NODES: usize = LongPoll::MAX_WAITING;

    /// The most nodes one `waitForPairing` may ask about.
    pub const MAX_NODES_PER_POLL: usize = LongPoll::MAX_PER_POLL;

    /// Tell a node that is long-polling this endpoint what to do: at once if it is waiting
    /// now, or when it next asks. This is how a Resource Manager without a server of its own
    /// is asked to pair.
    pub fn instruct_waiting_node(&self, client: NodeId, action: WaitAction) {
        self.long_poll.instruct(client, action);
    }

    /// The nodes that are long-polling this endpoint, and what they say of themselves.
    #[must_use]
    pub fn waiting_nodes(&self) -> Vec<(NodeId, WaitingNode)> {
        self.long_poll.waiting()
    }
}

/// What the routes do.
impl Endpoint {
    pub(super) fn now(&self) -> Timestamp {
        (self.clock)()
    }

    pub(super) fn description(&self) -> &EndpointDescription {
        &self.description
    }

    pub(super) fn nodes(&self) -> Result<Vec<NodeDescription>, ConnectError> {
        let nodes = self.store.nodes().map_err(internal)?;
        Ok(nodes.into_iter().map(|(node, _)| node).collect())
    }

    pub(super) fn emit(&self, event: Event) {
        if let Some(handler) = &self.on_event {
            handler(event);
        }
    }

    pub(super) fn request_pairing(
        &self,
        request: &PairingRequest,
    ) -> Result<(Timestamp, PairingAccepted), ConnectError> {
        let entropy = PairingEntropy {
            challenge: random()?,
            attempt_id: random()?,
        };
        let mut state = self.lock();
        // Read under the lock, or it could be a clock older than another request's.
        let now = self.now();
        let node = self.target(request)?;
        let token = self.store.pairing_token(node.id, now).map_err(internal)?;
        state
            .pairing
            .request_pairing(&node, token.as_ref(), request, &entropy, now)
    }

    /// `S2C-OAS pairing/requestPairing`: `nodeId` when the client knows it, `nodeIdAlias`
    /// when it has the code, neither when the endpoint hosts exactly one node.
    fn target(&self, request: &PairingRequest) -> Result<NodeDescription, ConnectError> {
        let refused = |error_message| {
            ConnectError::Refused(PairingRefused {
                error_message,
                additional_info: None,
            })
        };
        let mut nodes = self.store.nodes().map_err(internal)?.into_iter();
        let (found, otherwise) = match (&request.node_id, &request.node_id_alias) {
            (Some(_), Some(_)) => (None, PairingErrorMessage::ParsingError),
            (Some(id), None) => (
                nodes.find(|(node, _)| node.id == *id),
                PairingErrorMessage::NodeNotFound,
            ),
            (None, Some(alias)) => (
                nodes.find(|(_, known)| known.as_ref() == Some(alias)),
                PairingErrorMessage::NodeNotFound,
            ),
            (None, None) => (
                nodes.next().filter(|_| nodes.next().is_none()),
                PairingErrorMessage::NoNodeIdProvided,
            ),
        };
        found
            .map(|(node, _)| node)
            .ok_or_else(|| refused(otherwise))
    }

    pub(super) fn request_connection_details(
        &self,
        bearer: &str,
        request: &ConnectionDetailsRequest,
    ) -> Result<ConnectionDetails, ConnectError> {
        let entropy = random()?;
        let mut state = self.lock();
        state
            .pairing
            .request_connection_details(bearer, request, &entropy, self.now())
    }

    pub(super) fn post_connection_details(
        &self,
        bearer: &str,
        post: &ConnectionDetailsPost,
    ) -> Result<(), ConnectError> {
        let mut state = self.lock();
        state
            .pairing
            .post_connection_details(bearer, post, self.now())
    }

    pub(super) fn finalize_pairing(
        &self,
        bearer: &str,
        body: FinalizePairing,
    ) -> Result<(), ConnectError> {
        let event = {
            let mut state = self.lock();
            let stored = state
                .pairing
                .finalize(bearer, body, self.now(), |pairing| {
                    self.save_new(pairing).map_err(internal)
                })?;
            stored.map(|(pairing, displaced)| Self::paired(&mut state, pairing, displaced))
        };
        if let Some(event) = event {
            self.emit(event);
        }
        Ok(())
    }

    /// Save a new pairing, and drop the ones it displaces after it, so that a failure in
    /// between leaves the node paired with somebody. Repeating it is harmless.
    fn save_new(&self, pairing: Pairing) -> Result<(PairedNode, Vec<PairedNode>), StoreError> {
        let is_rm = pairing.remote.role.other() == Role::Rm;
        let pairing = PairedNode::from(pairing);
        // `S2C §Pairing process`: "A RM can only be paired with one CEM at a time."
        let displaced: Vec<_> = if is_rm {
            let mut all = self.store.pairings()?;
            all.retain(|old| {
                old.local == pairing.local
                    && old.key() != pairing.key()
                    && !matches!(old.access, Access::Revoked)
            });
            all
        } else {
            Vec::new()
        };
        self.store.save(&pairing)?;
        for old in &displaced {
            self.drop_pairing(old)?;
        }
        self.store.pairing_token_used(pairing.local)?;
        Ok((pairing, displaced))
    }

    fn drop_pairing(&self, pairing: &PairedNode) -> Result<(), StoreError> {
        match pairing.access {
            Access::Server(_) => self.store.save(&PairedNode {
                access: Access::Revoked,
                ..pairing.clone()
            }),
            Access::Client(_) => self.store.remove(pairing.key()),
            Access::Revoked => Ok(()),
        }
    }

    fn paired(state: &mut State, pairing: PairedNode, displaced: Vec<PairedNode>) -> Event {
        state.end(pairing.key());
        for old in &displaced {
            state.end(old.key());
        }
        crate::trace::event!(
            info,
            node = %pairing.local,
            remote = %pairing.remote.id,
            displaced = displaced.len(),
            "paired"
        );
        Event::Paired { pairing, displaced }
    }

    fn session_server(&self) -> Result<SessionInitServer, ConnectError> {
        let communication = self.communication.as_ref().ok_or(ConnectError::NotPaired)?;
        let server = SessionInitServer::new(communication.websocket_url.clone());
        Ok(match &self.s2_message_versions {
            Some(versions) => server.with_s2_message_versions(versions.clone()),
            None => server,
        })
    }

    pub(super) fn initiate_session(
        &self,
        bearer: &AccessToken,
        request: SessionRequest,
    ) -> Result<SessionGrant, ConnectError> {
        let server = self.session_server()?;
        let entropy = random()?;
        let key = PairingKey {
            local: request.server_node_id,
            remote: request.client_node_id,
        };
        let _state = self.lock();
        let mut pairing = self
            .store
            .pairing(key)
            .map_err(internal)?
            .ok_or(ConnectError::NotPaired)?;
        let tokens = match &mut pairing.access {
            Access::Server(tokens) => tokens,
            Access::Client(_) => return Err(ConnectError::NotPaired),
            Access::Revoked => {
                return Err(ConnectError::SessionRefused(SessionRefused {
                    error_message: SessionErrorMessage::NoLongerPaired,
                    additional_info: None,
                }));
            }
        };
        let mut grant = server.initiate_session(tokens, bearer, &request, &entropy, self.now())?;
        if let Some(node) = request.client_node_description
            && node.id == pairing.remote.id
            && node.role == pairing.remote.role
        {
            pairing.remote = node;
        }
        if let Some(endpoint) = request.client_endpoint_description {
            pairing.remote_endpoint = endpoint;
        }
        self.store.save(&pairing).map_err(internal)?;
        grant.server_node_description = self.nodes()?.into_iter().find(|n| n.id == key.local);
        grant.server_endpoint_description = Some(self.description.clone());
        Ok(grant)
    }

    pub(super) fn confirm_access_token(
        &self,
        bearer: &AccessToken,
    ) -> Result<CommunicationDetails, ConnectError> {
        let server = self.session_server()?;
        let entropy = random()?;
        let mut state = self.lock();
        let now = self.now();
        // Every pairing is examined, so the time taken does not say which one matched.
        let found =
            self.store
                .pairings()
                .map_err(internal)?
                .into_iter()
                .fold(None, |found, pairing| match &pairing.access {
                    Access::Server(tokens) if tokens.is_pending(bearer, now) => Some(pairing),
                    _ => found,
                });
        let mut pairing = found.ok_or(ConnectError::NotPaired)?;
        let Access::Server(tokens) = &mut pairing.access else {
            return Err(ConnectError::NotPaired);
        };
        let details = server.confirm_access_token(tokens, bearer, &entropy, now)?;
        self.store.save(&pairing).map_err(internal)?;

        let key = pairing.key();
        let CommunicationDetails::WebSocket {
            websocket_token, ..
        } = &details;
        state.issued.retain(|issued| issued.key != key);
        state.issued.push(Issued {
            key,
            token: websocket_token.clone(),
            at: now,
        });
        Ok(details)
    }

    pub(super) fn unpair_request(
        &self,
        bearer: &AccessToken,
        request: &UnpairRequest,
    ) -> Result<(), ConnectError> {
        let key = PairingKey {
            local: request.server_node_id,
            remote: request.client_node_id,
        };
        {
            let mut state = self.lock();
            match self.store.pairing(key).map_err(internal)? {
                Some(PairedNode {
                    access: Access::Server(tokens),
                    ..
                }) if tokens.is_active(bearer) => {}
                _ => return Err(ConnectError::NotPaired),
            }
            self.store.remove(key).map_err(internal)?;
            state.end(key);
        }
        self.emit(Event::Unpaired(key));
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic can only come from the host's store, and then nothing has changed yet.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// An open S2 connection, tracked by its [`Endpoint`] until this is dropped.
///
/// `S2C §Termination`: "After two nodes have unpaired, the S2 WebSocket connection **MUST**
/// be terminated immediately." [`ended`](Self::ended) says when.
#[derive(Debug)]
pub struct LiveSession {
    key: PairingKey,
    id: u64,
    ended: tokio::sync::watch::Receiver<bool>,
    endpoint: Weak<Endpoint>,
}

impl LiveSession {
    /// The pairing this connection belongs to.
    #[must_use]
    pub const fn key(&self) -> PairingKey {
        self.key
    }

    /// Resolves when the connection must be closed: the nodes were unpaired, or the peer
    /// connected again.
    pub fn ended(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut ended = self.ended.clone();
        async move {
            // An error means the endpoint is gone, and the connection with it.
            let _ = ended.wait_for(|ended| *ended).await;
        }
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        if let Some(endpoint) = self.endpoint.upgrade() {
            endpoint.lock().live.retain(|live| live.id != self.id);
        }
    }
}

/// `500`: `S2C §6`, a server that cannot store a token "must not accept the session and
/// responds with an error code 500".
#[allow(clippy::needless_pass_by_value)]
fn internal(error: StoreError) -> ConnectError {
    crate::trace::event!(error, error = %error, "the store failed");
    ConnectError::Internal
}

/// Secrets come from the operating system's generator, or not at all.
fn random<const N: usize>() -> Result<[u8; N], ConnectError> {
    use rand::TryRng as _;
    let mut bytes = [0; N];
    rand::rngs::SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|e| internal(Box::new(e)))?;
    Ok(bytes)
}
