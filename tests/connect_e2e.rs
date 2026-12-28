//! S2 Connect end to end: a real HTTPS server with a real self-signed certificate, and the
//! real clients, on loopback.
//!
//! A pairing takes a second at least, because the server must wait that long.

#![cfg(all(
    feature = "connect-client",
    feature = "connect-server",
    any(feature = "tls-ring", feature = "tls-aws-lc-rs")
))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use s2_kit::connect::client::{BoxError, Error, LanClient, Pairing, Session};
use s2_kit::connect::proto::*;
use s2_kit::connect::server::{
    Access, Endpoint, Event, Limits, LocalSubnets, MAX_BODY_BYTES, Memory, PairedNode, PairingKey,
    Store, StoreError, lan_router, router, serve, serve_with, websocket_router,
};
use s2_kit::connect::tls::{LanCa, SelfSignedEndpoint, TlsClient, TlsPolicy};
use s2_kit::io::{Dialled, Driver, WebSocket};
use s2_kit::prelude::{CemConfig, CemSession, MessageKind, RmConfig, RmEvent, RmSession};
use s2_kit::types::{Timestamp, WireProfile};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

// ---------------------------------------------------------------------------
// Two homes to pair in
// ---------------------------------------------------------------------------

fn id(id: &str) -> NodeId {
    NodeId::parse(id).unwrap()
}

fn node(name: &str, role: Role) -> NodeDescription {
    NodeDescription {
        id: id(name),
        brand: "Acme".into(),
        logo_url: None,
        kind: "test".into(),
        model_name: format!("model of {name}"),
        user_defined_name: None,
        role,
    }
}

fn in_lan() -> EndpointDescription {
    EndpointDescription {
        name: Some("Acme home".into()),
        logo_url: None,
        deployment: Some(Deployment::Lan),
    }
}

fn token() -> PairingToken {
    PairingToken::parse("A1b2C3d4", TokenKind::Static).unwrap()
}

fn code(code: &str) -> PairingCode {
    PairingCode::parse(code, TokenKind::Static).unwrap()
}

/// `persist` for a disk that works.
#[allow(clippy::unnecessary_wraps)]
fn stored(_: &Peer) -> Result<(), BoxError> {
    Ok(())
}

/// A [`Memory`] whose disk can fill up.
struct Disk {
    memory: Arc<Memory>,
    full: AtomicBool,
}

impl Store for Disk {
    fn nodes(&self) -> Result<Vec<(NodeDescription, Option<NodeIdAlias>)>, StoreError> {
        self.memory.nodes()
    }
    fn pairing_token(
        &self,
        node: NodeId,
        now: Timestamp,
    ) -> Result<Option<PairingToken>, StoreError> {
        self.memory.pairing_token(node, now)
    }
    fn pairings(&self) -> Result<Vec<PairedNode>, StoreError> {
        self.memory.pairings()
    }
    fn save(&self, pairing: &PairedNode) -> Result<(), StoreError> {
        if self.full.load(SeqCst) {
            return Err("disk full".into());
        }
        // Through JSON, so that what is tested is what a real store reads back.
        let row = serde_json::to_string(pairing)?;
        self.memory.save(&serde_json::from_str(&row)?)
    }
    fn remove(&self, key: PairingKey) -> Result<(), StoreError> {
        self.memory.remove(key)
    }
}

/// A running LAN endpoint with one node, whose alias is its identifier without the dash,
/// open for pairing with [`token`].
struct Home {
    base: String,
    port: u16,
    disk: Arc<Disk>,
    endpoint: Arc<Endpoint>,
    identity: SelfSignedEndpoint,
    events: Arc<Mutex<Vec<Event>>>,
    shutdown: tokio::sync::oneshot::Sender<()>,
    served: tokio::task::JoinHandle<()>,
}

async fn home(name: &str, role: Role) -> Home {
    let memory = Memory::new();
    let alias = NodeIdAlias::parse(&name.replace('-', "")).unwrap();
    memory.add_node(node(name, role), Some(alias));
    memory.open_for_pairing(id(name), token());
    let disk = Arc::new(Disk {
        memory,
        full: AtomicBool::new(false),
    });
    home_with(disk, &LanCa::generate().unwrap(), Limits::default()).await
}

async fn home_with(disk: Arc<Disk>, ca: &LanCa, limits: Limits) -> Home {
    let identity = ca.issue(["localhost"]).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("https://localhost:{port}/");
    let events = Arc::new(Mutex::new(Vec::new()));
    let log = events.clone();
    let endpoint = Arc::new(
        Endpoint::lan(disk.clone(), in_lan(), identity.leaf)
            .with_communication_server(CommunicationServer {
                initiate_session_url: base.clone(),
                websocket_url: format!("wss://localhost:{port}/s2"),
                ca: identity.ca,
            })
            .on_event(move |event| log.lock().unwrap().push(event)),
    );
    let subnets = LocalSubnets::detect().unwrap().allowing_loopback();
    let app = lan_router(endpoint.clone(), subnets).merge(websocket_router(
        endpoint.clone(),
        "/s2",
        |_pairing, socket| async move {
            let config = CemConfig::default().pre_negotiated(WireProfile::V1_0_0);
            let mut cem = CemSession::new(config);
            cem.open(Timestamp::now());
            let _ = Driver::new(socket).run(&mut cem, |_, _| {}).await;
        },
    ));
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    let config = identity.server_config().unwrap();
    let served = tokio::spawn(async move {
        let stop = async { drop(stopped.await) };
        serve_with(listener, config, app, stop, limits).await;
    });
    Home {
        base,
        port,
        disk,
        endpoint,
        identity,
        events,
        shutdown,
        served,
    }
}

impl Home {
    fn pairing(&self, local: &str, remote: &str) -> Option<PairedNode> {
        let (local, remote) = (id(local), id(remote));
        self.disk.pairing(PairingKey { local, remote }).unwrap()
    }

    async fn stop(self) {
        let _ = self.shutdown.send(());
        self.served.await.unwrap();
    }
}

/// A client pairing with the home at `base`.
fn pairing(base: &str, name: &str, role: Role) -> Pairing {
    Pairing::lan(base, node(name, role), in_lan()).unwrap()
}

/// `rm-1` paired with the CEM `cem-1`, and its side of the sessions.
async fn paired() -> (Home, Session) {
    let hub = home("cem-1", Role::Cem).await;
    let made = pairing(&hub.base, "rm-1", Role::Rm)
        .run(code("cem1-A1b2C3d4"))
        .await
        .unwrap();
    let session = Session::new(made.peer().unwrap()).unwrap();
    (hub, session)
}

/// That pairing, as the hub knows it.
fn hub_key() -> PairingKey {
    PairingKey {
        local: id("cem-1"),
        remote: id("rm-1"),
    }
}

/// A client that takes any certificate, for requests the crate's own clients never make.
fn raw() -> reqwest::Client {
    let tls = TlsClient::new(&TlsPolicy::LanPairingOnly).unwrap();
    reqwest::Client::builder()
        .use_preconfigured_tls((*tls.config()).clone())
        .build()
        .unwrap()
}

async fn dial(session: &mut Session) -> Dialled {
    let credentials = session.initiate(stored).await.unwrap();
    WebSocket::connect_with_policy(
        &credentials.websocket_url,
        Some(credentials.websocket_token.as_str()),
        &session.policy(),
    )
    .await
    .unwrap()
}

/// An `RmSession` over a socket, until the manager behind it acknowledges its details.
async fn speak(socket: Dialled) -> (Driver<Dialled>, RmSession) {
    let mut rm = RmSession::new(
        RmConfig::default().pre_negotiated(WireProfile::V1_0_0),
        s2_kit::testing::battery_details(),
    );
    rm.open(Timestamp::now());
    let mut driver = Driver::new(socket);
    for _ in 0..8 {
        driver.step(&mut rm).await;
        while let Some(event) = rm.poll_event() {
            if let RmEvent::Acked(handle) = event
                && handle.kind == MessageKind::ResourceManagerDetails
            {
                return (driver, rm);
            }
        }
    }
    panic!("the manager did not answer");
}

async fn closes(driver: &mut Driver<Dialled>, rm: &mut RmSession) -> bool {
    let closed = async {
        while !rm.state().is_closed() {
            driver.step(rm).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(3), closed)
        .await
        .is_ok()
}

// ---------------------------------------------------------------------------
// Pairing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_resource_manager_pairs_with_a_hub_and_pins_its_ca() {
    let hub = home("cem-1", Role::Cem).await;
    let made = pairing(&hub.base, "rm-1", Role::Rm)
        .run(code("cem1-A1b2C3d4"))
        .await
        .unwrap();
    assert_eq!(made.remote.model_name, "model of cem-1");
    assert_eq!(made.communication_server, Role::Cem);
    let peer = made.peer().unwrap();
    assert_eq!(peer.pin, Some(hub.identity.ca));
    assert_eq!(peer.initiate_session_url, hub.base, "without a version");
    assert!(peer.policy().authenticates());

    let stored = hub.pairing("cem-1", "rm-1").unwrap();
    assert_eq!(stored.remote.model_name, "model of rm-1");
    assert!(matches!(
        &hub.events.lock().unwrap()[..],
        [Event::Paired { displaced, .. }] if displaced.is_empty()
    ));
    hub.stop().await;
}

/// `S2C §Pairing process`: "A CEM can be paired with multiple RMs at the same time. A RM
/// can only be paired with one CEM at a time." Here the CEMs are the pairing clients, and
/// so the communication servers.
#[tokio::test]
async fn a_hub_pairs_with_a_resource_manager_and_displaces_the_previous_one() {
    let charger = home("rm-1", Role::Rm).await;
    let mut hubs = Vec::new();
    for name in ["cem-1", "cem-2"] {
        if !hubs.is_empty() {
            // The charger takes one attempt a second.
            tokio::time::sleep(Duration::from_millis(1_100)).await;
        }
        let hub = home(name, Role::Cem).await;
        pairing(&charger.base, name, Role::Cem)
            .with_communication_server(CommunicationServer {
                initiate_session_url: hub.base.clone(),
                websocket_url: format!("wss://localhost:{}/s2", hub.port),
                ca: hub.identity.ca,
            })
            .to_node(id("rm-1"))
            .run_and_store(code("A1b2C3d4"), |made| hub.endpoint.adopt(made.clone()))
            .await
            .unwrap();
        hubs.push(hub);
    }
    let old = {
        let events = charger.events.lock().unwrap();
        let [_, Event::Paired { pairing, displaced }] = &events[..] else {
            panic!("{events:?}");
        };
        assert_eq!(pairing.remote.id, id("cem-2"));
        assert_eq!(displaced.len(), 1);
        displaced[0].peer().unwrap().clone()
    };
    assert_eq!(charger.disk.pairings().unwrap().len(), 1);

    // The charger connects to the new one, keeping its tokens in the endpoint's store.
    let stored = charger.pairing("rm-1", "cem-2").unwrap();
    let mut session = Session::new(stored.peer().unwrap().clone()).unwrap();
    for _ in 0..2 {
        session
            .initiate(|peer| charger.endpoint.save_peer(peer))
            .await
            .unwrap();
    }
    let stored = charger.pairing("rm-1", "cem-2").unwrap();
    let mut session = Session::new(stored.peer().unwrap().clone()).unwrap();
    session.initiate(self::stored).await.unwrap();

    // And tells the old one.
    assert!(hubs[0].pairing("cem-1", "rm-1").is_some());
    Session::new(old.clone()).unwrap().unpair().await.unwrap();
    assert!(hubs[0].pairing("cem-1", "rm-1").is_none());
    assert!(
        charger.endpoint.save_peer(&old).is_err(),
        "a pairing that ended is not brought back"
    );
}

/// Somebody between the two passes the first request on untouched, so that the challenge
/// succeeds, and answers the next connection himself.
#[tokio::test]
async fn nobody_takes_a_pairing_over_after_the_challenge() {
    let hub = home("cem-1", Role::Cem).await;
    let evil = LanCa::generate().unwrap().issue(["localhost"]).unwrap();
    let evil = tokio_rustls::TlsAcceptor::from(evil.server_config().unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let loot = Arc::new(Mutex::new(Vec::new()));
    let (taken, hub_port) = (loot.clone(), hub.port);
    tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        let mut server = TcpStream::connect(("127.0.0.1", hub_port)).await.unwrap();
        let (mut up, mut down) = (vec![0; 65_536], vec![0; 65_536]);
        let mut asked = Instant::now();
        loop {
            tokio::select! {
                n = client.read(&mut up) => {
                    let n = n.unwrap();
                    server.write_all(&up[..n]).await.unwrap();
                    asked = Instant::now();
                }
                n = server.read(&mut down) => {
                    let n = n.unwrap();
                    client.write_all(&down[..n]).await.unwrap();
                    // The answer that took a second is the acceptance. Cut the line.
                    if asked.elapsed() > Duration::from_millis(700) {
                        break;
                    }
                }
            }
        }
        drop(client);
        loop {
            let (client, _) = listener.accept().await.unwrap();
            if let Ok(mut client) = evil.accept(client).await {
                let mut request = vec![0; 65_536];
                let n = client.read(&mut request).await.unwrap_or(0);
                if n > 0 {
                    let text = String::from_utf8_lossy(&request[..n]).into_owned();
                    taken.lock().unwrap().push(text);
                }
            }
        }
    });
    let result = pairing(&format!("https://localhost:{port}/"), "rm-1", Role::Rm)
        .run(code("cem1-A1b2C3d4"))
        .await;
    assert!(matches!(result, Err(Error::Transport { .. })), "{result:?}");
    assert!(
        loot.lock().unwrap().is_empty(),
        "{:?}",
        loot.lock().unwrap()
    );
    assert!(hub.pairing("cem-1", "rm-1").is_none());
}

/// The rate limit is one attempt at a time for each node, so an attempt that is given up
/// without a word would block the node for fifteen seconds.
#[tokio::test]
async fn a_wrong_code_costs_a_second_and_does_not_block_the_right_one() {
    let hub = home("cem-1", Role::Cem).await;
    let client = pairing(&hub.base, "rm-1", Role::Rm);
    let started = Instant::now();
    let result = client.run(code("cem1-WRONGTOKEN")).await;
    assert!(matches!(
        result,
        Err(Error::Protocol(ConnectError::ChallengeFailed))
    ));
    assert!(started.elapsed() >= Duration::from_secs(1));

    tokio::time::sleep(Duration::from_millis(1_100)).await;
    client.run(code("cem1-A1b2C3d4")).await.unwrap();
}

#[tokio::test]
async fn a_refusal_says_why() {
    let hub = home("cem-1", Role::Cem).await;
    let refused =
        async |name, role, typed| match pairing(&hub.base, name, role).run(code(typed)).await {
            Err(Error::Protocol(ConnectError::Refused(refused))) => refused.error_message,
            other => panic!("{other:?}"),
        };
    assert_eq!(
        refused("rm-1", Role::Rm, "nosuch-A1b2C3d4").await,
        PairingErrorMessage::NodeNotFound
    );
    assert_eq!(
        refused("cem-2", Role::Cem, "cem1-A1b2C3d4").await,
        PairingErrorMessage::InvalidCombinationOfRoles
    );
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    hub.disk.memory.close_pairing(id("cem-1"));
    assert_eq!(
        refused("rm-1", Role::Rm, "cem1-A1b2C3d4").await,
        PairingErrorMessage::NoValidPairingTokenOnPairingServer
    );
}

#[tokio::test]
async fn of_two_attempts_at_once_one_is_asked_to_come_back() {
    let hub = home("cem-1", Role::Cem).await;
    let (one, two) = (
        pairing(&hub.base, "rm-1", Role::Rm),
        pairing(&hub.base, "rm-2", Role::Rm),
    );
    let (one, two) = tokio::join!(
        one.run(code("cem1-A1b2C3d4")),
        two.run(code("cem1-A1b2C3d4"))
    );
    let (Ok(_), Err(busy)) = (if one.is_ok() { (one, two) } else { (two, one) }) else {
        panic!("one of them pairs, and only one");
    };
    assert!(
        matches!(busy, Error::Http { status, .. } if status.0 == 503),
        "{busy}"
    );
    assert!(busy.is_transient());
}

#[tokio::test]
async fn the_pairing_budget_is_read_from_the_clock_at_each_step() {
    static CALLS: AtomicBool = AtomicBool::new(false);
    let hub = home("cem-1", Role::Cem).await;
    let result = pairing(&hub.base, "rm-1", Role::Rm)
        .with_clock(|| {
            let late = i64::from(CALLS.swap(true, SeqCst)) * 16;
            Timestamp::from_unix(1_700_000_000 + late, 0)
        })
        .run(code("cem1-A1b2C3d4"))
        .await;
    assert!(matches!(
        result,
        Err(Error::Protocol(ConnectError::Expired { .. }))
    ));
}

/// `S2C §Invalid interactions`: "The only exception is receiving the same request twice."
/// And `S2C §Versioning of OpenAPI files`: "adding items to certain lists of enums … is
/// considered backwards compatible".
#[tokio::test]
async fn a_client_may_repeat_itself_and_offer_what_does_not_exist_yet() {
    let hub = home("cem-1", Role::Cem).await;
    let http = raw();
    let post = async |operation: &str, bearer: &str, body: serde_json::Value| {
        http.post(format!("{}v1/{operation}", hub.base))
            .bearer_auth(bearer)
            .json(&body)
            .send()
            .await
            .unwrap()
    };
    let mut machine = PairingClient::new(node("rm-1", Role::Rm), in_lan(), code("cem1-A1b2C3d4"));
    let mut request = serde_json::to_value(machine.request_pairing(&[5; 32]).unwrap()).unwrap();
    request["supportedCommunicationProtocols"] = serde_json::json!(["MQTT", "WebSocket"]);
    request["supportedHmacHashingAlgorithms"] = serde_json::json!(["SHA512", "SHA256"]);
    let accepted: PairingAccepted = post("requestPairing", "x", request)
        .await
        .json()
        .await
        .unwrap();
    let bearer = accepted.pairing_attempt_id.as_str().to_string();
    let binding = hub.identity.leaf.binding();
    machine
        .accept(accepted, &binding, Deployment::Lan, Timestamp::now())
        .unwrap();
    let ask = serde_json::to_value(machine.request_connection_details().unwrap()).unwrap();
    let mut tokens = Vec::new();
    for _ in 0..2 {
        let answer = post("requestConnectionDetails", &bearer, ask.clone()).await;
        tokens.push(
            answer
                .json::<ConnectionDetails>()
                .await
                .unwrap()
                .access_token,
        );
    }
    assert!(tokens[0].verify(&tokens[1]));

    let done = serde_json::json!({ "success": true });
    hub.disk.full.store(true, SeqCst);
    let failed = post("finalizePairing", &bearer, done.clone()).await;
    assert_eq!(failed.status(), 500);
    hub.disk.full.store(false, SeqCst);
    for _ in 0..2 {
        let answer = post("finalizePairing", &bearer, done.clone()).await;
        assert_eq!(answer.status(), 204);
    }
    assert_eq!(hub.events.lock().unwrap().len(), 1, "stored once");
}

#[tokio::test]
async fn plain_http_is_refused_before_anything_is_sent() {
    let refused = Pairing::lan("http://localhost/", node("rm-1", Role::Rm), in_lan());
    assert!(matches!(refused, Err(Error::Url(_))));
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_token_opens_one_websocket_and_only_against_the_pinned_ca() {
    let (hub, mut session) = paired().await;
    let credentials = session.initiate(stored).await.unwrap();
    assert_eq!(credentials.profile, Some(WireProfile::V1_0_0));
    let (url, bearer) = (
        credentials.websocket_url.as_str(),
        credentials.websocket_token.as_str(),
    );
    for refused in [
        // The public PKI does not know this CA, and pairing's policy knows nobody.
        WebSocket::connect(url, Some(bearer)).await,
        WebSocket::connect_with_policy(url, Some(bearer), &TlsPolicy::LanPairingOnly).await,
        WebSocket::connect_with_policy(url, None, &session.policy()).await,
        WebSocket::connect_with_policy(url, Some("guess"), &session.policy()).await,
    ] {
        assert!(refused.is_err());
    }
    let policy = session.policy();
    let open = || WebSocket::connect_with_policy(url, Some(bearer), &policy);
    let first = open().await.unwrap();
    assert!(open().await.is_err(), "\"valid for a single connection\"");
    let (mut driver, mut rm) = speak(first).await;
    assert_eq!(hub.endpoint.live_sessions(), [hub_key()]);

    // The peer comes back, so the connection it lost is over.
    speak(dial(&mut session).await).await;
    assert!(closes(&mut driver, &mut rm).await);
}

/// The new token must be on disk before the server hears it was received.
#[tokio::test]
async fn a_crash_at_any_point_of_an_initiation_leaves_a_record_that_works() {
    let (_hub, mut session) = paired().await;
    let mut disk = serde_json::to_string(session.peer()).unwrap();

    // Before the confirmation is sent: written, and then the power goes.
    let result = session
        .initiate(|peer| {
            disk = serde_json::to_string(peer).unwrap();
            Err("power cut")
        })
        .await;
    assert!(matches!(&result, Err(e @ Error::Store(_)) if e.is_transient()));
    let mut session = Session::new(serde_json::from_str(&disk).unwrap()).unwrap();

    // After it is sent, and before the old token is dropped.
    let mut writes = 0;
    session
        .initiate(|peer| {
            writes += 1;
            if writes == 1 {
                disk = serde_json::to_string(peer).unwrap();
                Ok(())
            } else {
                Err("power cut")
            }
        })
        .await
        .unwrap();
    assert_eq!(writes, 2);
    let mut session = Session::new(serde_json::from_str(&disk).unwrap()).unwrap();
    session.initiate(stored).await.unwrap();
    assert_eq!(session.peer().tokens.len(), 1);
}

/// `S2C §6`: a server that cannot store the token "must not accept the session and responds
/// with an error code 500".
#[tokio::test]
async fn a_server_that_cannot_store_a_token_keeps_the_old_one() {
    let (hub, mut session) = paired().await;
    hub.disk.full.store(true, SeqCst);
    let error = session.initiate(stored).await.unwrap_err();
    assert!(matches!(&error, Error::Http { status, .. } if status.0 == 500));
    assert!(error.is_transient());
    hub.disk.full.store(false, SeqCst);

    // The grant is stored, and the confirmation is not.
    let disk = hub.disk.clone();
    let error = session
        .initiate(|_| {
            disk.full.store(true, SeqCst);
            Ok::<_, BoxError>(())
        })
        .await
        .unwrap_err();
    assert!(error.is_transient(), "{error}");
    hub.disk.full.store(false, SeqCst);
    session.initiate(stored).await.unwrap();
}

/// The CA survives a restart, and so do the pairings; the leaf certificate need not.
#[tokio::test]
async fn an_endpoint_that_restarts_is_still_trusted() {
    let hub = home("cem-1", Role::Cem).await;
    let (ca, disk) = (LanCa::generate().unwrap(), hub.disk.clone());
    let before = home_with(disk.clone(), &ca, Limits::default()).await;
    let made = pairing(&before.base, "rm-1", Role::Rm)
        .run(code("cem1-A1b2C3d4"))
        .await
        .unwrap();
    let mut peer = made.peer().unwrap();
    let old_leaf = before.identity.leaf;
    before.stop().await;

    let ca = LanCa::from_pem(&ca.to_pem()).unwrap();
    let after = home_with(disk, &ca, Limits::default()).await;
    assert_ne!(after.identity.leaf, old_leaf);
    peer.initiate_session_url.clone_from(&after.base);
    let mut session = Session::new(peer.clone()).unwrap();
    speak(dial(&mut session).await).await;

    // Another CA with the same name is another endpoint.
    peer.pin = Some(LanCa::generate().unwrap().fingerprint());
    let mut session = Session::new(peer).unwrap();
    assert!(matches!(
        session.initiate(stored).await,
        Err(Error::Transport { .. })
    ));
}

#[tokio::test]
async fn an_endpoint_that_is_away_costs_nothing_but_time() {
    let (hub, mut session) = paired().await;
    hub.stop().await;
    for _ in 0..2 {
        let error = session.initiate(stored).await.unwrap_err();
        assert!(error.is_transient(), "{error}");
        assert!(session.unpair().await.is_err());
        assert_eq!(session.peer().tokens.len(), 1);
    }
}

/// One access token for each pairing: any paired client could otherwise pose as another.
#[tokio::test]
async fn a_token_works_for_its_own_pairing_only() {
    let (hub, session) = paired().await;
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    // The static code is printed on the hub, and still good.
    let second = pairing(&hub.base, "rm-2", Role::Rm)
        .run(code("cem1-A1b2C3d4"))
        .await
        .unwrap();
    assert_eq!(hub.disk.pairings().unwrap().len(), 2);
    let impostor = Peer {
        tokens: session.peer().tokens.clone(),
        ..second.peer().unwrap()
    };
    let error = Session::new(impostor).unwrap().initiate(stored).await;
    assert!(error.unwrap_err().is_unpaired());
}

#[tokio::test]
async fn a_node_says_what_it_is_now_when_it_connects() {
    let (hub, session) = paired().await;
    let mut updated = node("rm-1", Role::Rm);
    updated.user_defined_name = Some("Garage".into());
    let mut session = session.with_description(updated, in_lan());
    let credentials = session.initiate(stored).await.unwrap();
    let stored = hub.pairing("cem-1", "rm-1").unwrap();
    assert_eq!(stored.remote.user_defined_name.as_deref(), Some("Garage"));
    assert_eq!(credentials.server_node_description.unwrap().id, id("cem-1"));
}

// ---------------------------------------------------------------------------
// Unpairing
// ---------------------------------------------------------------------------

/// `S2C §Termination`: "After two nodes have unpaired, the S2 WebSocket connection
/// **MUST** be terminated immediately."
#[tokio::test]
async fn a_client_that_unpairs_ends_its_connection() {
    let (hub, mut session) = paired().await;
    let (mut driver, mut rm) = speak(dial(&mut session).await).await;
    session.unpair().await.unwrap();
    assert!(closes(&mut driver, &mut rm).await);
    assert!(session.peer().tokens.is_empty());
    assert!(hub.pairing("cem-1", "rm-1").is_none());
    assert!(matches!(
        hub.events.lock().unwrap().last(),
        Some(Event::Unpaired(key)) if *key == hub_key()
    ));
    let error = session.initiate(stored).await.unwrap_err();
    assert!(error.is_unpaired());
}

/// `S2C §Unpairing by the communication server`: "first it **must** remove all security
/// information", and the next `initiateSession` "**must** fail with the `No longer paired`
/// response".
#[tokio::test]
async fn a_server_that_unpairs_ends_the_connection_and_says_so() {
    let (hub, mut session) = paired().await;
    let (mut driver, mut rm) = speak(dial(&mut session).await).await;
    assert!(hub.endpoint.unpair(hub_key()).unwrap().is_none());
    assert!(closes(&mut driver, &mut rm).await);
    assert!(hub.endpoint.live_sessions().is_empty());
    let stored_pairing = hub.pairing("cem-1", "rm-1").unwrap();
    assert!(matches!(stored_pairing.access, Access::Revoked));

    let record = session.peer().clone();
    // However often it is asked: the first answer may be lost.
    for _ in 0..2 {
        let mut session = Session::new(record.clone()).unwrap();
        let error = session.initiate(stored).await.unwrap_err();
        assert!(error.is_unpaired() && !error.is_transient());
        assert!(session.peer().tokens.is_empty());
    }
}

/// Whatever comes first, no connection outlives its pairing.
#[tokio::test]
async fn unpairing_and_connecting_at_once_leaves_no_connection() {
    let (hub, mut session) = paired().await;
    let first = session.initiate(stored).await.unwrap();
    let live = hub
        .endpoint
        .accept_connection(first.websocket_token.as_str())
        .unwrap();
    let unused = session.initiate(stored).await.unwrap();
    hub.endpoint.unpair(hub_key()).unwrap();
    assert!(
        hub.endpoint
            .accept_connection(unused.websocket_token.as_str())
            .is_none()
    );
    tokio::time::timeout(Duration::from_secs(1), live.ended())
        .await
        .expect("ended");

    // The host may also remove the record itself.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let made = pairing(&hub.base, "rm-1", Role::Rm)
        .run(code("cem1-A1b2C3d4"))
        .await
        .unwrap();
    let mut session = Session::new(made.peer().unwrap()).unwrap();
    let credentials = session.initiate(stored).await.unwrap();
    hub.disk.remove(hub_key()).unwrap();
    assert!(
        hub.endpoint
            .accept_connection(credentials.websocket_token.as_str())
            .is_none()
    );
}

// ---------------------------------------------------------------------------
// The LAN operations
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_lan_endpoint_describes_itself_and_a_wan_one_does_not() {
    let hub = home("cem-1", Role::Cem).await;
    let client = LanClient::new(&hub.base).unwrap();
    assert_eq!(client.endpoint().await.unwrap(), in_lan());
    assert_eq!(client.nodes().await.unwrap(), [node("cem-1", Role::Cem)]);
    let prepare = PreparePairing {
        client_node_description: node("rm-1", Role::Rm),
        client_endpoint_description: in_lan(),
        server_node_id: id("cem-1"),
    };
    client.prepare_pairing(&prepare).await.unwrap();
    assert!(matches!(
        &hub.events.lock().unwrap()[..],
        [Event::PreparePairing(heard)] if *heard == prepare
    ));

    let identity = LanCa::generate().unwrap().issue(["localhost"]).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let endpoint = Endpoint::wan(
        hub.disk.clone(),
        EndpointDescription::default(),
        "localhost",
    );
    let config = identity.server_config().unwrap();
    let app = router(Arc::new(endpoint));
    tokio::spawn(serve(listener, config, app, core::future::pending()));
    let client = LanClient::new(&format!("https://localhost:{port}/")).unwrap();
    for error in [
        client.endpoint().await.unwrap_err(),
        client.nodes().await.unwrap_err(),
    ] {
        assert!(matches!(error, Error::Http { status, .. } if status.0 == 404));
    }
}

fn waiting(name: &str) -> WaitForPairing {
    WaitForPairing {
        client_node_id: id(name),
        client_node_description: None,
        client_endpoint_description: None,
        error_message: None,
    }
}

#[tokio::test]
async fn a_node_without_a_server_is_told_what_to_do_by_long_polling() {
    let hub = home("cem-1", Role::Cem).await;
    let client = LanClient::new(&hub.base).unwrap();
    let mut mine = waiting("rm-1");
    mine.client_node_description = Some(node("rm-1", Role::Rm));
    let tell = |name, action| {
        let endpoint = hub.endpoint.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            endpoint.instruct_waiting_node(id(name), action);
        });
    };
    tell("rm-1", WaitAction::RequestPairing);
    let started = Instant::now();
    let told = client.wait_for_pairing(&[mine.clone()]).await.unwrap();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].action, WaitAction::RequestPairing);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "not after the hold"
    );
    let known = hub.endpoint.waiting_nodes();
    assert_eq!(known[0].1.description, Some(node("rm-1", Role::Rm)));

    // Once. The next answer is empty: an instruction for another node ended the wait.
    tell("rm-2", WaitAction::PreparePairing);
    assert!(client.wait_for_pairing(&[mine]).await.unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Peers that do not mean well
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_unauthenticated_caller_cannot_make_the_endpoint_grow() {
    let hub = home("cem-1", Role::Cem).await;
    let answer = raw()
        .post(format!("{}v1/requestPairing", hub.base))
        .header("content-type", "application/json")
        .body("x".repeat(MAX_BODY_BYTES + 1))
        .send()
        .await;
    // Refused with the body half sent, which some clients report as an error.
    assert!(answer.is_err() || answer.unwrap().status() == 413);

    let client = LanClient::new(&hub.base).unwrap();
    let endpoint = hub.endpoint.clone();
    let waking = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            endpoint.instruct_waiting_node(id("nobody"), WaitAction::PreparePairing);
        }
    });
    let batches = Endpoint::MAX_WAITING_NODES / Endpoint::MAX_NODES_PER_POLL + 2;
    for batch in 0..batches {
        let nodes: Vec<_> = (0..Endpoint::MAX_NODES_PER_POLL)
            .map(|i| waiting(&format!("flood-{batch}-{i}")))
            .collect();
        client.wait_for_pairing(&nodes).await.unwrap();
    }
    waking.abort();
    assert_eq!(
        hub.endpoint.waiting_nodes().len(),
        Endpoint::MAX_WAITING_NODES
    );
}

/// Whoever answers a pairing request is not authenticated yet either.
#[tokio::test]
async fn an_endpoint_cannot_answer_with_megabytes() {
    let flood = || async { "x".repeat(4 * 1024 * 1024) };
    let app = axum::Router::new().fallback(flood);
    let identity = LanCa::generate().unwrap().issue(["localhost"]).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = identity.server_config().unwrap();
    tokio::spawn(serve(listener, config, app, core::future::pending()));
    let error = pairing(&format!("https://localhost:{port}/"), "rm-1", Role::Rm)
        .run(code("A1b2C3d4"))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::ResponseTooLarge { .. }), "{error}");
    assert!(!error.is_transient());
}

async fn connect(port: u16) -> tokio_rustls::client::TlsStream<TcpStream> {
    let tls = TlsClient::new(&TlsPolicy::LanPairingOnly).unwrap();
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    tokio_rustls::TlsConnector::from(tls.config())
        .connect("localhost".try_into().unwrap(), stream)
        .await
        .unwrap()
}

/// How long the server leaves a connection open, up to three seconds.
async fn open_for(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Duration {
    let started = Instant::now();
    let mut answer = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut answer)).await;
    started.elapsed()
}

#[tokio::test]
async fn connections_that_say_nothing_or_too_little_are_closed() {
    let ms = Duration::from_millis;
    let limits = Limits {
        connections: 64,
        connections_per_peer: 4,
        handshake: ms(300),
        idle: ms(300),
        request: ms(300),
        write: ms(300),
    };
    let quiet = home("cem-1", Role::Cem).await;
    let hub = home_with(quiet.disk.clone(), &LanCa::generate().unwrap(), limits).await;
    let request = "POST /v1/requestPairing HTTP/1.1\r\nhost: x\r\n\
                   content-type: application/json\r\ncontent-length: 1000\r\n\r\n{";

    let mut no_handshake = TcpStream::connect(("127.0.0.1", hub.port)).await.unwrap();
    let mut no_request = connect(hub.port).await;
    let mut no_body = connect(hub.port).await;
    no_body.write_all(request.as_bytes()).await.unwrap();
    let mut no_second_request = connect(hub.port).await;
    let index = b"GET / HTTP/1.1\r\nhost: x\r\n\r\n";
    no_second_request.write_all(index).await.unwrap();

    // That is four from this address.
    let mut fifth = TcpStream::connect(("127.0.0.1", hub.port)).await.unwrap();
    assert!(open_for(&mut fifth).await < ms(200));

    let opened = tokio::join!(
        open_for(&mut no_handshake),
        open_for(&mut no_request),
        open_for(&mut no_body),
        open_for(&mut no_second_request),
    );
    for open in [opened.0, opened.1, opened.2, opened.3] {
        assert!(open < ms(1_500), "{opened:?}");
    }
    // Their places are free again.
    connect(hub.port).await;
}

#[tokio::test]
async fn shutting_down_ends_every_connection() {
    let (hub, mut session) = paired().await;
    let (mut driver, mut rm) = speak(dial(&mut session).await).await;
    let mut idle = connect(hub.port).await;
    let started = Instant::now();
    hub.stop().await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(open_for(&mut idle).await < Duration::from_secs(1));
    assert!(closes(&mut driver, &mut rm).await);
}
