//! Driving a pairing over HTTPS.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::connect::proto::{
    self, CommunicationServer, ConnectError, Deployment, EndpointDescription, FinalizePairing,
    HmacBinding, NextStep, NodeDescription, NodeId, PairingAccepted, PairingAttemptId,
    PairingClient, PairingCode,
};
use crate::connect::tls::{TlsClient, TlsPolicy};
use crate::types::{ProtocolVersion, Timestamp};

use super::http::{BoxError, Error, Http, parse, random};

/// `operationId` `confirmPairing` in the OpenAPI file (erratum E28).
const FINALIZE: &str = "finalizePairing";

/// Pairs with one endpoint.
///
/// ```no_run
/// use s2_kit::connect::client::{Pairing, Session};
/// use s2_kit::connect::proto::*;
///
/// # async fn run(me: NodeDescription) -> Result<(), Box<dyn std::error::Error>> {
/// // What the end user typed, and the URL discovery found.
/// let code = PairingCode::parse("hub7-A1b2C3", TokenKind::Static)?;
/// let pairing = Pairing::lan("https://hub.local/", me, EndpointDescription::default())?
///     .run(code)
///     .await?;
///
/// // A Resource Manager in a LAN always connects to its CEM. Persist this record.
/// let peer = pairing.peer().ok_or("this node is the communication server")?;
/// let session = Session::new(peer)?;
/// # let _ = session;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Pairing {
    base_url: String,
    /// How the server is reached.
    deployment: Deployment,
    local: NodeDescription,
    local_endpoint: EndpointDescription,
    target: Option<NodeId>,
    communication: Option<CommunicationServer>,
    s2_message_versions: Option<Vec<ProtocolVersion>>,
    force: bool,
    clock: fn() -> Timestamp,
}

impl Pairing {
    /// How long a single request may take: less than the fifteen seconds of an attempt.
    pub const REQUEST_TIMEOUT: core::time::Duration = core::time::Duration::from_secs(10);

    /// Pair with an endpoint in the same LAN, whose certificate the pairing code vouches
    /// for: see [`connect::tls`](crate::connect::tls).
    pub fn lan(
        base_url: &str,
        local: NodeDescription,
        local_endpoint: EndpointDescription,
    ) -> Result<Self, Error> {
        Self::new(base_url, Deployment::Lan, local, local_endpoint)
    }

    /// Pair with an endpoint on the public internet, whose certificate the public PKI
    /// vouches for.
    pub fn wan(
        base_url: &str,
        local: NodeDescription,
        local_endpoint: EndpointDescription,
    ) -> Result<Self, Error> {
        Self::new(base_url, Deployment::Wan, local, local_endpoint)
    }

    fn new(
        base_url: &str,
        deployment: Deployment,
        local: NodeDescription,
        local_endpoint: EndpointDescription,
    ) -> Result<Self, Error> {
        let pairing = Self {
            base_url: base_url.to_string(),
            deployment,
            local,
            local_endpoint,
            target: None,
            communication: None,
            s2_message_versions: None,
            force: false,
            clock: Timestamp::now,
        };
        // Report an unusable URL now, and not after a person has typed a code.
        pairing.connect()?;
        Ok(pairing)
    }

    /// A connection for one attempt: under [`TlsPolicy::LanPairingOnly`], one server.
    fn connect(&self) -> Result<Http, Error> {
        let policy = match self.deployment {
            Deployment::Lan => TlsPolicy::LanPairingOnly,
            Deployment::Wan => TlsPolicy::Web,
        };
        Http::new(
            &self.base_url,
            TlsClient::new(&policy)?,
            Self::REQUEST_TIMEOUT,
        )
    }

    /// Name the server's node by its identifier, when it is known from
    /// [`LanClient::nodes`](super::LanClient::nodes), instead of the code's alias.
    #[must_use]
    pub fn to_node(mut self, node: NodeId) -> Self {
        self.target = Some(node);
        self
    }

    /// Where the peer connects, when this node turns out to be the communication server:
    /// a CEM pairing with a Resource Manager in the LAN, or a WAN node pairing with a LAN
    /// one. Store such a pairing with [`run_and_store`](Self::run_and_store).
    #[must_use]
    pub fn with_communication_server(mut self, communication: CommunicationServer) -> Self {
        self.communication = Some(communication);
        self
    }

    /// Offer a different set of S2 JSON message versions, newest first.
    #[must_use]
    pub fn with_s2_message_versions(mut self, versions: Vec<ProtocolVersion>) -> Self {
        self.s2_message_versions = Some(versions);
        self
    }

    /// Pair even with no S2 message version in common.
    #[must_use]
    pub fn forcing(mut self) -> Self {
        self.force = true;
        self
    }

    /// Use another clock, for a test.
    #[must_use]
    pub fn with_clock(mut self, clock: fn() -> Timestamp) -> Self {
        self.clock = clock;
        self
    }

    /// Pair. It takes a second at least, which the server must wait.
    pub async fn run(&self, code: PairingCode) -> Result<proto::Pairing, Error> {
        self.run_and_store(code, |_| Ok::<_, BoxError>(())).await
    }

    /// Pair, and persist the pairing **before** the server hears that it is complete.
    ///
    /// For a node that is the communication server: the peer may connect the moment it
    /// hears, and must be known by then. With an endpoint that is
    /// `|pairing| endpoint.adopt(pairing.clone())`.
    ///
    /// When `store` succeeds and this fails, the last answer was lost and the peer may be
    /// paired or not; pairing again settles it.
    pub async fn run_and_store<E: Into<BoxError>>(
        &self,
        code: PairingCode,
        store: impl FnOnce(&proto::Pairing) -> Result<(), E>,
    ) -> Result<proto::Pairing, Error> {
        const OPERATION: &str = "requestPairing";

        let http = self.connect()?;
        let mut machine = PairingClient::new(self.local.clone(), self.local_endpoint.clone(), code);
        if let Some(node) = self.target {
            machine = machine.to_node(node);
        }
        if let Some(versions) = &self.s2_message_versions {
            machine = machine.with_s2_message_versions(versions.clone());
        }
        if self.force {
            machine = machine.forcing();
        }

        let request = machine.request_pairing(&random()?)?;
        let answer = http
            .post(OPERATION, None, Some(&request))
            .await
            .map_err(refusal)?;
        // From here the server holds an attempt, and refuses others for this node until it
        // is over. Whatever goes wrong, say so.
        let (bearer, result) = match parse::<PairingAccepted>(OPERATION, &answer) {
            Ok(accepted) => {
                let bearer = accepted.pairing_attempt_id.clone();
                let result = self
                    .finish(&http, &mut machine, accepted, &bearer, store)
                    .await;
                (Some(bearer), result)
            }
            Err(e) => (attempt_id(&answer), Err(e)),
        };
        if let (Some(bearer), Err(e)) = (bearer, &result) {
            crate::trace::event!(info, error = %e, "giving up the pairing attempt");
            let given_up = FinalizePairing { success: false };
            let _ = http
                .post(FINALIZE, Some(bearer.as_str()), Some(&given_up))
                .await;
        }
        result
    }

    /// Steps 4 to 10.
    async fn finish<E: Into<BoxError>>(
        &self,
        http: &Http,
        machine: &mut PairingClient,
        accepted: PairingAccepted,
        bearer: &PairingAttemptId,
        store: impl FnOnce(&proto::Pairing) -> Result<(), E>,
    ) -> Result<proto::Pairing, Error> {
        let bearer = Some(bearer.as_str());
        let captured = http.tls().captured();
        let binding = match (self.deployment, captured, http.base().host_str()) {
            (Deployment::Lan, Some(identity), _) => identity.leaf.binding(),
            (Deployment::Wan, _, Some(host)) => HmacBinding::DomainName(host.to_string()),
            _ => return Err(ConnectError::ChallengeFailed.into()),
        };
        match machine.accept(accepted, &binding, self.deployment, (self.clock)())? {
            NextStep::RequestConnectionDetails => {
                const OPERATION: &str = "requestConnectionDetails";
                let ask = machine.request_connection_details()?;
                let answer = http.post(OPERATION, bearer, Some(&ask)).await?;
                machine.connection_details(
                    parse(OPERATION, &answer)?,
                    captured.map(|identity| identity.root),
                    (self.clock)(),
                )?;
            }
            NextStep::PostConnectionDetails => {
                let communication = self
                    .communication
                    .as_ref()
                    .ok_or(Error::NoCommunicationServer)?;
                let post =
                    machine.post_connection_details(communication, &random()?, (self.clock)())?;
                http.post("postConnectionDetails", bearer, Some(&post))
                    .await
                    .map_err(refusal)?;
            }
        }
        let (body, pairing) = machine.finalize((self.clock)())?;
        store(&pairing).map_err(|e| Error::Store(e.into()))?;
        if let Err(e) = http.post(FINALIZE, bearer, Some(&body)).await {
            if !e.is_transient() {
                return Err(e);
            }
            // The server answers a repeated request as it did the first.
            http.post(FINALIZE, bearer, Some(&body)).await?;
        }
        crate::trace::event!(info, remote = %pairing.remote.id, "paired");
        Ok(pairing)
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
        && let Ok(refused) = serde_json::from_str(detail)
    {
        return ConnectError::Refused(refused).into();
    }
    error
}

/// The attempt named by an acceptance that is otherwise not understood.
fn attempt_id(answer: &str) -> Option<PairingAttemptId> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Partial {
        pairing_attempt_id: PairingAttemptId,
    }
    serde_json::from_str::<Partial>(answer)
        .ok()
        .map(|partial| partial.pairing_attempt_id)
}
