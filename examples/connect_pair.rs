//! S2 Connect end to end, in one process: discover nothing, pair, and open a session.
//!
//! A Resource Manager (an EV charger) pairs with a Customer Energy Manager (a home hub)
//! over a real TLS connection on loopback, then initiates a session and comes back with
//! somewhere to connect a WebSocket. It is the shape of a real deployment with the network
//! shrunk to nothing:
//!
//! ```console
//! $ cargo run --example connect_pair --features connect-client,connect-server
//! ```
//!
//! The interesting part is what the certificate does. During pairing, the charger does
//! *not* verify the hub's certificate — it cannot, the hub minted it itself — and instead
//! mixes its fingerprint into the challenge response. If the hub's answer comes out right,
//! the certificate was the right one, and from that moment on everything runs against the
//! CA pinned from that same chain — including the WebSocket at the end, which is where the
//! two S2 engines finally meet.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::wildcard_imports
)]

use std::sync::Arc;

use s2_kit::connect::client::{BoxError, Pairing, Session};
use s2_kit::connect::proto::*;
use s2_kit::connect::server::{
    Endpoint, LocalSubnets, Memory, lan_router, serve, websocket_router,
};
use s2_kit::connect::tls::LanCa;
use s2_kit::io::{Driver, WebSocket};
use s2_kit::prelude::{CemConfig, CemEvent, CemSession, MessageKind, RmConfig, RmEvent, RmSession};
use s2_kit::types::{Timestamp, WireProfile};

fn describe(id: &str, role: Role, kind: &str, model: &str) -> NodeDescription {
    NodeDescription {
        id: NodeId::parse(id).unwrap(),
        brand: "Acme".into(),
        logo_url: None,
        kind: kind.into(),
        model_name: model.into(),
        user_defined_name: None,
        role,
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // ---------------------------------------------------------------------
    // The hub: a LAN endpoint, so it is its own certificate authority.
    // ---------------------------------------------------------------------
    // A real one stores `ca.to_pem()` and loads it at the next start.
    let ca = LanCa::generate()?;
    let identity = ca.issue(["localhost"])?;
    println!("hub leaf fingerprint  {}", identity.leaf);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let base = format!("https://localhost:{port}/");

    // `Memory` forgets; implement `Store` over whatever the device has.
    let store = Memory::new();
    let hub = describe("cem-1", Role::Cem, "CEM", "Home hub");
    let hub_id = hub.id;
    store.add_node(hub, Some(NodeIdAlias::parse("hub7")?));

    // Both nodes are in the LAN, so the CEM is the communication server.
    let endpoint = Arc::new(
        Endpoint::lan(store.clone(), EndpointDescription::default(), identity.leaf)
            .with_communication_server(CommunicationServer {
                initiate_session_url: base.clone(),
                websocket_url: format!("wss://localhost:{port}/s2"),
                ca: identity.ca,
            }),
    );
    // Loopback counts as the LAN in this demo only.
    let subnets = LocalSubnets::detect()?.allowing_loopback();
    let app = lan_router(endpoint.clone(), subnets).merge(websocket_router(
        endpoint,
        "/s2",
        |pairing, socket| async move {
            println!("hub accepted socket  from {}", pairing.remote);
            let mut cem = CemSession::new(CemConfig::default().pre_negotiated(WireProfile::V1_0_0));
            cem.open(Timestamp::now());
            let _ = Driver::new(socket)
                .run(&mut cem, |event, _session| {
                    if let CemEvent::ResourceDescribed(details) = event {
                        println!("hub learned about    {}", details.resource_id);
                    }
                })
                .await;
        },
    ));
    let config = identity.server_config()?;
    tokio::spawn(serve(listener, config, app, std::future::pending()));

    // The code printed on the hub.
    store.open_for_pairing(hub_id, PairingToken::parse("A1b2C3d4", TokenKind::Static)?);
    println!("hub shows code        hub7-A1b2C3d4\n");

    // ---------------------------------------------------------------------
    // The charger: somebody types in the code, and it pairs.
    // ---------------------------------------------------------------------
    let charger = describe("rm-1", Role::Rm, "EVSE", "Charger 9000");
    let code = PairingCode::parse("hub7-A1b2C3d4", TokenKind::Static)?;
    let started = std::time::Instant::now();
    let pairing = Pairing::lan(&base, charger, EndpointDescription::default())?
        .run(code)
        .await?;
    println!(
        "paired with           {} {}",
        pairing.remote.brand, pairing.remote.model_name
    );
    println!(
        "  took                {:.1?} (1 s is the mandatory delay)",
        started.elapsed()
    );

    // The one record the charger keeps. `disk` stands for its flash.
    let peer = pairing
        .peer()
        .ok_or("the hub is the communication server")?;
    println!("  pinned CA           {}\n", peer.pin.unwrap());
    let mut disk = serde_json::to_string(&peer)?;

    // ---------------------------------------------------------------------
    // A session. Every one replaces the access token, which is on disk before the hub
    // hears that it was received.
    // ---------------------------------------------------------------------
    let mut session = Session::new(serde_json::from_str(&disk)?)?;
    let credentials = session
        .initiate(|peer| {
            disk = serde_json::to_string(peer)?;
            Ok::<_, BoxError>(())
        })
        .await?;
    println!("session               {}", credentials.websocket_url);
    println!("  S2 JSON version     {:?}", credentials.profile);
    println!("  token expires       {}\n", credentials.expires());

    // `session.policy()` pins the hub's CA, which the public PKI has never heard of.
    let socket = WebSocket::connect_with_policy(
        &credentials.websocket_url,
        Some(credentials.websocket_token.as_str()),
        &session.policy(),
    )
    .await?;

    let mut rm = RmSession::new(
        RmConfig::default().pre_negotiated(WireProfile::V1_0_0),
        s2_kit::testing::battery_details(),
    );
    rm.open(Timestamp::now());
    let mut driver = Driver::new(socket);
    for _ in 0..6 {
        driver.step(&mut rm).await;
        while let Some(event) = rm.poll_event() {
            if let RmEvent::Acked(handle) = event
                && handle.kind == MessageKind::ResourceManagerDetails
            {
                println!("hub acknowledged      ResourceManagerDetails\n");
                println!("That is the whole of S2 Connect: a code typed by a person, an HMAC");
                println!("bound to a certificate nobody had a reason to trust, and an S2");
                println!("session running over it.");
                return Ok(());
            }
        }
    }
    println!("the hub did not answer in time");
    Ok(())
}
