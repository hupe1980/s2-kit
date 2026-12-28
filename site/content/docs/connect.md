+++
title = "S2 Connect"
description = "S2 Connect in Rust: discover, pair and connect two S2 nodes. Covers LAN certificate trust, the HMAC challenge-response, access tokens, the WebSocket and unpairing."
weight = 40
[extra]
seo_title = "S2 Connect in Rust: discovery, pairing and TLS"
+++

S2 itself does not specify a transport. **S2 Connect** is the specification for IP: how
two nodes find each other, how a person's trust in both becomes a shared secret, and how
that secret becomes a WebSocket.

```text
 discovery          pairing                    session initiation        S2
 ─────────          ───────                    ──────────────────        ──
 _s2connect._tcp    requestPairing             initiateSession           wss://
 or a typed URL     → challenge/response       → replacement token       Authorization:
                    requestConnectionDetails   confirmAccessToken          Bearer …
                    or postConnectionDetails   → websocketUrl + token
                    finalizePairing
```

The protocol is `connect::proto`: pure state machines, `no_std`, behind the `connect`
feature. `connect-client` and `connect-server` drive it over HTTPS and imply it.

## URLs and API versions

Every URL one endpoint gives another — a DNS-SD `pairingUrl`, a typed URL, the
`initiateSessionUrl` from pairing — is **unversioned**: `https://EVSE1038.local/`, not
`…/v1/`. The server answers `GET /` with the API versions it serves, and the client
"**must** always first determine which version of the API it will use":

```console
$ curl -k https://EVSE1038.local/
["v1"]
```

`router` and `lan_router` serve that index; the clients read it before their first
operation. A URL that already ends in `v1/` is used as given.

## Three pairs of roles

- **CEM or RM** — what the device *is*.
- **HTTPS client or server** — who dials during pairing.
- **Communication client or server** — who accepts the WebSocket afterwards.

A WAN node is always the communication server; when both are in the LAN, the CEM is. "A
device developed solely for use as an RM in a LAN setup will never function as a
communication server."

## Trust in a LAN

A LAN device such as `EVSE1038.local` presents a self-signed certificate that no public
CA can vouch for. S2 Connect authenticates it with the **pairing token** the user carried
between devices, mixed with the server's **leaf certificate fingerprint** into the
challenge response. The certificate is used first, and trusted only if the HMAC is right:

> in case of a local server, the TLS certificate fingerprint is part of the challenge. So
> if the challenge succeeds, the certificate fingerprint is correct, and the certificate
> can be trusted. The client **must** pin the self-signed CA (root) certificate.

Only LAN pairing talks to an unauthenticated server, and `TlsPolicy` makes that explicit:

| Policy | Authenticates? | For |
|---|---|---|
| `Web` | yes, the platform's trust store | a WAN endpoint |
| `Pinned(fingerprint)` | yes, one certificate | every LAN connection *after* pairing |
| `LanPairingOnly` | **no** | the four pairing requests, and nothing else |

The first handshake of a pairing fixes the leaf certificate, and a later connection of the
same pairing that presents another is refused. TLS 1.3 is the only version spoken.

A pin is the SHA-256 fingerprint of the certificate, stored in the `Peer` record: from the
captured chain after a LAN pairing, or the `certificateFingerprint` a client posted when it
is to be the communication server (6B). A handshake passes when the leaf *is* the
pinned certificate, or when a certificate in the presented chain is and the leaf validates
against it — so a server that omits its root from the chain still connects.

Fingerprints are written as plain lowercase hexadecimal; colon-separated input is also
read. `certificateFingerprint` names the **CA**, while the HMAC binds the leaf
([erratum E19](@/docs/errata.md)).

## The challenge-response

The client challenges first and the server answers in the same round trip; the server's
challenge is answered one request *later*.

| Step | Who | What |
|---|---|---|
| 1 | client | `requestPairing` carrying `clientHmacChallenge` **only** — no response |
| 2–3 | server | computes `R_c`, generates `C_s` and an attempt id; answers after a mandatory one-second delay |
| 4 | client | checks `R_c` — where a man in the middle fails, and where the client learns it may pin the CA |
| 5 | client | computes `R_s` |
| 6 | client | `requestConnectionDetails` **or** `postConnectionDetails`, carrying `R_s` |
| 7 | server | checks `R_s`; a mismatch fails the attempt outright |
| 8 | client | `finalizePairing` |

## Brute force

The server must delay its answer by at least a second and handle attempts for a node
sequentially. Both live in the **state machine**: `PairingServer::request_pairing` returns
the answer together with the instant before which it may not be sent, and a *refused*
attempt consumes the rate-limit slot like a successful one.

Both directions of the challenge-response use the same formula, so a server's challenge
could be sent back to another node that holds the same token. s2-kit marks the challenges
it makes and refuses them from a client ([erratum E33](@/docs/errata.md)).

These rules bound **online** guessing only. `requestPairing` returns `HMAC(C_c, T ‖ F)`
for a caller-chosen challenge, and `F` is public, so one reachable request allows an
offline attack on the token. A four-character dynamic token is 14.7 million candidates,
seconds of GPU time. Use tokens longer than the minimum
([erratum E18](@/docs/errata.md)).

## One secret per pairing

The access token is generated **per pairing** from the operating system's CSPRNG
(`S2C §8A`: "**must**"). The host says only where to connect and which CA it uses:

```rust,ignore
use s2_kit::connect::proto::{CommunicationServer, EndpointDescription};
use s2_kit::connect::server::{Endpoint, LocalSubnets, lan_router, serve};
use s2_kit::connect::tls::LanCa;

// Made at the first start with `LanCa::generate()?`, stored with `to_pem()`.
let ca = LanCa::from_pem(&pem)?;
let identity = ca.issue(["hub.local"])?;

let endpoint = Arc::new(
    Endpoint::lan(store, EndpointDescription::default(), identity.leaf)
        .with_communication_server(CommunicationServer {
            initiate_session_url: "https://hub.local/".into(), // no version
            websocket_url: "wss://hub.local/s2".into(),
            ca: identity.ca,
        })
        .on_event(|event| println!("{event:?}")),
);
let app = lan_router(endpoint.clone(), LocalSubnets::detect()?);
serve(listener, identity.server_config()?, app, shutdown).await;
```

**Keep the CA.** Paired devices pin it, so an endpoint that starts with another one has to
be paired again with all of them. A new leaf from the same CA is fine.

### The store

`store` implements `server::Store`: `nodes`, `pairing_token`, `pairings`, `save` and
`remove`, each returning a `Result`. The endpoint writes **before** it answers, so an error
is a `500` and the peer tries again with what it has. `PairedNode` is the record, `serde`
all the way through; it holds secrets. `Memory` is the implementation for tests.

`PairedNode::access` says who connects: `Access::Server` when the peer does, and
`Access::Client(peer)` when this side does, with the `Peer` that `client::Session` takes. A
pairing made by this side's `client::Pairing` enters through `Endpoint::adopt`.

Pairings are stored under a `PairingKey { local, remote }`. Both halves are needed because
"a CEM can be paired with multiple RMs at the same time": a WAN endpoint hosting a
battery and a heat pump holds two pairings with one CEM.

## Session initiation is a two-phase commit

An access token is valid **one time**. Which token authenticates which request keeps a
lost reply from losing the pairing:

- `initiateSession` is authenticated with the token you hold, and returns a replacement.
- `confirmAccessToken` is authenticated with the **replacement**; presenting it proves you
  stored it.

Until then the token you hold stays in force. A client that crashed in between has both and
tries each. So the replacement must be on disk **before** it is presented, and
`Session::initiate` takes the function that puts it there:

```rust,ignore
let peer: Peer = serde_json::from_slice(&std::fs::read(path)?)?;
let mut session = Session::new(peer)?;
let credentials = session
    .initiate(|peer| std::fs::write(path, serde_json::to_vec(peer)?))
    .await?;
```

If the function fails, nothing has changed and the error is `Error::Store`.

The confirmation deadline is fifteen seconds. A late one is refused and changes nothing.
After an error, `Error::is_transient` says whether to wait for `Session::backoff` and try
again; `Error::is_unpaired` says that the server has forgotten this node, and only a new
pairing helps.

## The WebSocket token

`confirmAccessToken` returns a `websocketUrl` and a `websocketToken`. s2-kit keeps the
token on the server and checks the upgrade's `Authorization` header against it. The token
is valid for **one** connection and thirty seconds; reusing it is a `401`. A token and its
connection belong to one pairing and end with it.

```rust,ignore
use s2_kit::connect::server::websocket_router;
use s2_kit::io::Driver;
use s2_kit::prelude::*;

let ws = websocket_router(endpoint.clone(), "/s2", |pairing, socket| async move {
    // `pairing.remote` is the paired peer the token belonged to: which resource this is.
    let mut cem = CemSession::new(CemConfig::default().pre_negotiated(WireProfile::V1_0_0));
    cem.open(Timestamp::now());
    let _ = Driver::new(socket).run(&mut cem, |_event, _session| {}).await;
});
let app = lan_router(endpoint, subnets).merge(ws);
```

`ServerSocket` is an `io::TextTransport`, like the client's `io::WebSocket`, so the driver
works on either end.

The token travels only over `wss://`: the client refuses a `ws://` `websocketUrl`, and the
dialler refuses a bearer on a plaintext socket ("S2 **MUST NOT** be sent over unencrypted
channels"). Loopback tests opt in with `WebSocketOptions::allow_insecure_bearer`.

## Unpairing ends the session

"After two nodes have unpaired, the S2 WebSocket connection **MUST** be terminated
immediately." `websocket_router` registers every socket it accepts, and each of these
closes it:

- the client calls `unpair`;
- the host calls `Endpoint::unpair(key)`, which also answers the peer's next
  `initiateSession` with `NoLongerPaired`, so it stops retrying;
- a pairing is replaced: the same two nodes pair again, or a Resource Manager pairs with a
  new CEM ("A RM can only be paired with one CEM at a time").

The driver pings every thirty seconds and closes a connection silent (no message, no
pong) for ninety. A half-open TCP link becomes a `Closed` event with a reconnection hint,
drawn as `random(0, min(600 s, 2 s × 2ⁿ))`.

On the client side, dial with the policy pairing produced:

```rust,ignore
let socket = WebSocket::connect_with_policy(
    &credentials.websocket_url,
    Some(credentials.websocket_token.as_str()),
    &session.policy(),         // the pinned CA, not the public PKI
).await?;
```

`WebSocket::connect` verifies against the platform trust store: right for WAN, and it
fails against a LAN endpoint's self-minted certificate.

## Three routers

`GET /v1/nodes` discloses the brand, model and role of every flexible device, and
`/preparePairing` makes a device display its pairing code. Neither carries a bearer: the
subnet is the access control.

| Builder | Serves | Needs |
|---|---|---|
| `router(endpoint)` | the authenticated pairing and session-initiation operations | nothing |
| `lan_router(endpoint, subnets)` | those **plus** the LAN-only ones, behind the subnet check | `LocalSubnets` — loopback excluded unless `allowing_loopback()`, since behind a reverse proxy every request comes from `127.0.0.1` |
| `websocket_router(endpoint, path, handler)` | the S2 WebSocket, behind the communication token | a handler |

`serve` runs any of them over TLS and takes the limits on connections and time from
`Limits`: 256 connections, 32 from one address, 10 seconds for a handshake, 30 for a
request. `serve_with` changes them.

A WAN endpoint mounts `router`, and the absent routes answer `404` as the specification
recommends. `lan_router` cannot be built without the subnets. An RM in a LAN mounts no
`websocket_router`.

## A Resource Manager with no server

Some RMs are "purely an HTTPS client". They dial out and wait: `POST /v1/waitForPairing`
is held open for twenty seconds (the specification allows twenty-five) and answered as
soon as there is an instruction, or with `204` when there is none.

```rust,ignore
// On the device with no server:
loop {
    for instruction in client.wait_for_pairing(&mine).await? {
        if instruction.action == WaitAction::RequestPairing {
            // start `Pairing::run` now
        }
    }
}

// On the endpoint, when a person presses the button:
endpoint.instruct_waiting_node(node, WaitAction::RequestPairing);
```

`204` means "ask again", not failure. A queued instruction wakes a waiting request
immediately. `Endpoint::waiting_nodes` lists these clients for a user interface — the
counterpart of `GET /v1/nodes`.

## TLS cryptography provider

s2-kit uses `CryptoProvider::get_default()` if the application installed one, and falls
back to a bundled provider otherwise. Every configuration it builds names its provider
explicitly (including the one behind `WebSocket::connect`), so `rustls` never resolves one
from crate features — which **panics** when that is empty or ambiguous. With no provider
at all you get an `Error` naming the two features and `install_default`.

| Feature | Backend | Pick it for |
|---|---|---|
| `tls-aws-lc-rs` *(default)* | `aws-lc-rs` | `rustls`'s own default: post-quantum key exchange, FIPS-certifiable. It compiles C, and some targets need `cmake` for it. |
| `tls-ring` | `ring` 0.17 | Targets that `aws-lc-rs` does not build for. Set `default-features = false` and name `std`, `uuid` and `tls-ring`. |

Only one is linked, and CI runs the end-to-end pairing suite on each.

## Trying it

```console
$ cargo run --example connect_pair --features connect-client,connect-server
```

This pairs a charger with a hub over real TLS on loopback, then initiates two sessions —
covering the version index, the mandatory second, certificate pinning and token rotation.
