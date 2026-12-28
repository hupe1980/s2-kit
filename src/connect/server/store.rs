//! What an endpoint must remember.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

use crate::connect::proto::{
    EndpointDescription, NodeDescription, NodeId, NodeIdAlias, Pairing, PairingToken, Peer,
    ServerTokens,
};
use crate::types::{Duration, Timestamp};

/// Which pairing: one of this endpoint's nodes, and the remote node it is paired with.
///
/// Both, because neither is unique alone: a CEM is paired with many Resource Managers, and
/// an endpoint may host two Resource Managers paired with one CEM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PairingKey {
    /// One of this endpoint's nodes.
    pub local: NodeId,
    /// The node it is paired with.
    pub remote: NodeId,
}

/// One pairing, as it is stored. It holds secrets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedNode {
    /// Which of our nodes.
    pub local: NodeId,
    /// Who they are.
    pub remote: NodeDescription,
    /// Where they are.
    pub remote_endpoint: EndpointDescription,
    /// Who connects to whom, and with what.
    pub access: Access,
}

/// Which side of the communication this endpoint is, and what that takes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Access {
    /// This endpoint is the communication server: the peer connects, with one of these.
    Server(ServerTokens),
    /// The peer is the communication server: connect to it, with
    /// [`client::Session`](crate::connect::client::Session).
    Client(Peer),
    /// Unpaired by this endpoint. The secrets are gone; the rest stays until the next
    /// pairing, because the peer has yet to hear: `S2C §Unpairing by the communication
    /// server`, "The next … HTTPS API request **must** fail with the `No longer paired`
    /// response".
    Revoked,
}

impl PairedNode {
    /// The key this pairing is stored under.
    #[must_use]
    pub fn key(&self) -> PairingKey {
        PairingKey {
            local: self.local,
            remote: self.remote.id,
        }
    }

    /// How to connect to the peer, when it is the communication server.
    #[must_use]
    pub fn peer(&self) -> Option<&Peer> {
        match &self.access {
            Access::Client(peer) => Some(peer),
            Access::Server(_) | Access::Revoked => None,
        }
    }
}

impl From<Pairing> for PairedNode {
    fn from(pairing: Pairing) -> Self {
        Self {
            access: match pairing.peer() {
                Some(peer) => Access::Client(peer),
                None => Access::Server(ServerTokens::new(pairing.details.access_token)),
            },
            local: pairing.local,
            remote: pairing.remote,
            remote_endpoint: pairing.remote_endpoint,
        }
    }
}

/// Why a [`Store`] failed. It is logged; the peer hears only `500`.
pub type StoreError = Box<dyn core::error::Error + Send + Sync>;

/// Where an endpoint keeps its nodes and pairings.
///
/// A pairing is one record, [`PairedNode`], to be serialized whole: a row, a key, a file.
/// [`save`](Self::save) must have **persisted** it when it returns, because the endpoint
/// answers the peer next. An error leaves everything as it was: the peer hears `500`, keeps
/// the token it has, and tries again.
///
/// The methods are synchronous because the drivers beneath them are (`rusqlite`, `sled`, a
/// flash partition), and because the endpoint calls them one at a time, under the lock that
/// makes each token rotation atomic. A write that takes longer than a few milliseconds
/// belongs in `tokio::task::block_in_place`.
///
/// One [`Endpoint`](super::Endpoint) per store: unused communication tokens and open
/// connections are in its memory, not here.
pub trait Store: Send + Sync + 'static {
    /// The nodes this endpoint hosts, each with the alias its pairing code carries.
    fn nodes(&self) -> Result<Vec<(NodeDescription, Option<NodeIdAlias>)>, StoreError>;

    /// The pairing token of one of our nodes, if it accepts a pairing at `now`.
    ///
    /// `S2C §Pairing token`: "Static pairing tokens do not expire", and dynamic ones
    /// "**must** expire".
    fn pairing_token(
        &self,
        node: NodeId,
        now: Timestamp,
    ) -> Result<Option<PairingToken>, StoreError>;

    /// Called after a pairing with `node` is saved, to withdraw a dynamic token.
    fn pairing_token_used(&self, node: NodeId) -> Result<(), StoreError> {
        let _ = node;
        Ok(())
    }

    /// Every pairing, revoked ones included.
    fn pairings(&self) -> Result<Vec<PairedNode>, StoreError>;

    /// One pairing.
    fn pairing(&self, key: PairingKey) -> Result<Option<PairedNode>, StoreError> {
        Ok(self.pairings()?.into_iter().find(|p| p.key() == key))
    }

    /// Persist a pairing, replacing the one under the same key.
    fn save(&self, pairing: &PairedNode) -> Result<(), StoreError>;

    /// Forget a pairing. It is not an error if there is none.
    fn remove(&self, key: PairingKey) -> Result<(), StoreError>;
}

/// How long a dynamic pairing token stays valid.
///
/// `S2C §Pairing token`: "five minutes is the recommended duration".
pub const DYNAMIC_TOKEN_LIFETIME: Duration = Duration::from_secs(5 * 60);

/// A [`Store`] that forgets everything when the process ends: for tests, and for devices
/// that are paired again after every start.
#[derive(Debug, Default)]
pub struct Memory {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    nodes: BTreeMap<NodeId, (NodeDescription, Option<NodeIdAlias>)>,
    /// With the moment a dynamic one expires.
    tokens: BTreeMap<NodeId, (PairingToken, Option<Timestamp>)>,
    pairings: BTreeMap<PairingKey, PairedNode>,
}

impl Memory {
    /// An empty store.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Add one of our own nodes.
    pub fn add_node(&self, node: NodeDescription, alias: Option<NodeIdAlias>) {
        self.lock().nodes.insert(node.id, (node, alias));
    }

    /// Accept pairings with a **static** token, the one printed on the device, until
    /// [`close_pairing`](Self::close_pairing).
    pub fn open_for_pairing(&self, node: NodeId, token: PairingToken) {
        self.lock().tokens.insert(node, (token, None));
    }

    /// Accept one pairing with a **dynamic** token, the one just shown on a display, within
    /// [`DYNAMIC_TOKEN_LIFETIME`].
    pub fn open_for_pairing_dynamic(&self, node: NodeId, token: PairingToken, now: Timestamp) {
        let expires = now.checked_add(DYNAMIC_TOKEN_LIFETIME).unwrap_or(now);
        self.lock().tokens.insert(node, (token, Some(expires)));
    }

    /// Stop accepting pairings for a node.
    pub fn close_pairing(&self, node: NodeId) {
        self.lock().tokens.remove(&node);
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Store for Memory {
    fn nodes(&self) -> Result<Vec<(NodeDescription, Option<NodeIdAlias>)>, StoreError> {
        Ok(self.lock().nodes.values().cloned().collect())
    }

    fn pairing_token(
        &self,
        node: NodeId,
        now: Timestamp,
    ) -> Result<Option<PairingToken>, StoreError> {
        Ok(self
            .lock()
            .tokens
            .get(&node)
            .filter(|(_, expires)| expires.is_none_or(|at| now < at))
            .map(|(token, _)| token.clone()))
    }

    fn pairing_token_used(&self, node: NodeId) -> Result<(), StoreError> {
        let mut inner = self.lock();
        if let Some((_, Some(_))) = inner.tokens.get(&node) {
            inner.tokens.remove(&node);
        }
        Ok(())
    }

    fn pairings(&self) -> Result<Vec<PairedNode>, StoreError> {
        Ok(self.lock().pairings.values().cloned().collect())
    }

    fn save(&self, pairing: &PairedNode) -> Result<(), StoreError> {
        self.lock().pairings.insert(pairing.key(), pairing.clone());
        Ok(())
    }

    fn remove(&self, key: PairingKey) -> Result<(), StoreError> {
        self.lock().pairings.remove(&key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::proto::TokenKind;

    #[test]
    fn a_dynamic_token_is_for_one_pairing_within_five_minutes() {
        let store = Memory::new();
        let node = NodeId::parse("rm-1").unwrap();
        let token = || PairingToken::parse("A1b2C3d4", TokenKind::Dynamic).unwrap();
        let now = Timestamp::from_unix(1_700_000_000, 0);
        let later = now.checked_add(DYNAMIC_TOKEN_LIFETIME).unwrap();
        let open = |at| store.pairing_token(node, at).unwrap().is_some();

        store.open_for_pairing_dynamic(node, token(), now);
        assert!(open(now) && !open(later));
        store.pairing_token_used(node).unwrap();
        assert!(!open(now));

        store.open_for_pairing(node, token());
        store.pairing_token_used(node).unwrap();
        assert!(open(later), "a static one is printed on the device");
        store.close_pairing(node);
        assert!(!open(now));
    }
}
