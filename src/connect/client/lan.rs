//! The operations only LAN endpoints implement.
//!
//! The wire types and the reasoning are in [`proto::lan`](crate::connect::proto::lan);
//! this is the HTTP that carries them.

use alloc::vec::Vec;

use crate::connect::proto::{
    CancelPreparePairing, EndpointDescription, LONG_POLL_TIMEOUT, NodeDescription, PreparePairing,
    WaitForPairing, WaitInstruction,
};
use crate::connect::tls::TlsClient;

use super::http::{Error, Http, parse};

/// Asks a LAN endpoint what it is, before anyone has decided to pair with it.
#[derive(Debug)]
pub struct LanClient {
    http: Http,
    /// With a timeout longer than the server holds a `waitForPairing`.
    long_poll: Http,
}

impl LanClient {
    /// Point at an endpoint's base URL, as DNS-SD advertises it.
    ///
    /// Nothing this returns is authenticated: the certificate is whatever was presented.
    /// It is for showing to a person, who then pairs or does not.
    pub fn new(base_url: &str) -> Result<Self, Error> {
        let http = |timeout| Http::new(base_url, TlsClient::unauthenticated()?, timeout);
        Ok(Self {
            http: http(super::Pairing::REQUEST_TIMEOUT)?,
            long_poll: http(LONG_POLL_TIMEOUT.into())?,
        })
    }

    /// `GET /v1/endpoint` — the endpoint's own description.
    pub async fn endpoint(&self) -> Result<EndpointDescription, Error> {
        self.http.get("endpoint").await
    }

    /// `GET /v1/nodes` — every node this endpoint hosts.
    ///
    /// Note that the schema returns bare [`NodeDescription`]s, with no
    /// [`NodeIdAlias`](crate::connect::proto::NodeIdAlias) — so a user interface can show
    /// a list but cannot tell which entry a pairing code's alias names
    /// (erratum E21).
    pub async fn nodes(&self) -> Result<Vec<NodeDescription>, Error> {
        self.http.get("nodes").await
    }

    /// `POST /v1/preparePairing` — "the end user has started the process on the client".
    ///
    /// A hint that lets the server show the pairing code at the moment the user is looking
    /// for it. Best effort by design: "When a preparePairing is called, it is not
    /// guaranteed that a call to pairingRequest or cancelPreparePairing will follow."
    pub async fn prepare_pairing(&self, body: &PreparePairing) -> Result<(), Error> {
        self.http
            .post("preparePairing", None, Some(body))
            .await
            .map(drop)
    }

    /// `POST /v1/cancelPreparePairing` — the user changed their mind.
    pub async fn cancel_prepare_pairing(&self, body: &CancelPreparePairing) -> Result<(), Error> {
        self.http
            .post("cancelPreparePairing", None, Some(body))
            .await
            .map(drop)
    }

    /// `POST /v1/waitForPairing` — hold a request open until the endpoint has something
    /// to say.
    ///
    /// For a Resource Manager that is "purely an HTTPS client", which no CEM can dial. The
    /// server holds the request for up to
    /// [`LONG_POLL_HOLD`](crate::connect::proto::LONG_POLL_HOLD) and then answers `204`,
    /// read here as an empty list: nothing yet, ask again.
    ///
    /// `S2C §Long-polling`: "the client can represent multiple nodes so the request body
    /// and the response contains a list", and the server "may only provide at most one
    /// item for each clientNodeId". Call it in a loop:
    ///
    /// ```no_run
    /// # use s2_kit::connect::client::LanClient;
    /// # use s2_kit::connect::proto::{WaitAction, WaitForPairing};
    /// # async fn poll(client: &LanClient, mine: Vec<WaitForPairing>) -> Result<(), Box<dyn std::error::Error>> {
    /// loop {
    ///     for instruction in client.wait_for_pairing(&mine).await? {
    ///         match instruction.action {
    ///             WaitAction::RequestPairing => { /* start `Pairing::run` now */ }
    ///             WaitAction::SendNodeDescription => { /* answer with descriptions */ }
    ///             _ => {}
    ///         }
    ///     }
    /// }
    /// # }
    /// ```
    pub async fn wait_for_pairing(
        &self,
        nodes: &[WaitForPairing],
    ) -> Result<Vec<WaitInstruction>, Error> {
        const OPERATION: &str = "waitForPairing";
        let answer = self.long_poll.post(OPERATION, None, Some(&nodes)).await?;
        if answer.is_empty() {
            return Ok(Vec::new());
        }
        parse(OPERATION, &answer)
    }
}
