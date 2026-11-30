# s2-kit

[![crates.io](https://img.shields.io/crates/v/s2-kit)](https://crates.io/crates/s2-kit)
[![docs.rs](https://img.shields.io/docsrs/s2-kit)](https://docs.rs/s2-kit)
[![license](https://img.shields.io/crates/l/s2-kit)](#licence)

**⚡ The S2 energy flexibility standard in Rust.**

S2 — formally **EN 50491-12-2**, internationally IEC 63402-2-2 — is the European standard
for communicating energy flexibility between a **Customer Energy Manager** (CEM) and a
**Resource Manager** (RM). A battery, an EV charger, a heat pump or a PV inverter
describes *how* it can behave; the energy manager decides *why* it should. The standard's
own image is a menu: the resource writes it, the manager orders from it, and the resource
may always refuse.

`s2-kit` implements the two open specifications that make the standard usable over IP:

* **S2 JSON v1.0.0** — the 36 messages and 41 component types, their encoding, and the
  protocol around them: control-type selection, reception statuses, revocation, validity
  windows, timers and instruction lifecycles.
* **S2 Connect 1.0.0** — discovery, the pairing and session-initiation state machines, the
  HMAC challenge–response with its certificate binding, token rotation, and both HTTPS
  drivers.

```console
$ cargo add s2-kit
```

Rust 1.88 or later. The core is `no_std + alloc`.

📖 **[Documentation and guides](https://hupe1980.github.io/s2-kit)** ·
[API reference](https://docs.rs/s2-kit) ·
[Rule catalogue](https://hupe1980.github.io/s2-kit/reference/rules/) ·
[Conformance](https://hupe1980.github.io/s2-kit/reference/conformance/) ·
[Changelog](CHANGELOG.md)

---

## 🤔 Why another one

There is an official Rust crate, [`s2energy`](https://crates.io/crates/s2energy). This one
adds three things the ecosystem lacks.

**📐 A model that is provably the wire.** `s2energy` generates its types from a *modified*
copy of the schema that declares `ID` as `format: uuid`, although S2 JSON defines it as the
pattern `[a-zA-Z0-9\-_:]{2,64}`. A test here links `s2energy` and counts:

> **The official crate refuses 25 of the 43 messages in the standard's own published
> walkthroughs**, all with "UUID parsing failed". `s2-kit` reads all 43.

`s2-kit`'s types are hand-written and **proven** against the official schemas in CI, in
both directions.

**⚙️ A protocol engine.** Other implementations stop at "parse, acknowledge, dispatch".
`s2-kit` ships the state table, revocation, validity windows, timers and instruction
lifecycles, for both roles, sans-I/O.

**📋 Conformance.** The official certification tool is an empty repository, and the S2
Analyzer checks only the schema. `s2-kit` has a
[rule catalogue](https://hupe1980.github.io/s2-kit/reference/rules/) of numbered semantic
rules, each quoting the sentence it implements and each fired by a test, and an `Analyzer`
that runs them over a whole recorded conversation.

## ⚡ Ten lines

```rust
use s2_kit::prelude::*;

let details = ResourceManagerDetails::builder()
    .resource_id(Id::parse("battery-1")?)
    .roles(vec![Role::new(RoleType::EnergyStorage, Commodity::Electricity)])
    .instruction_processing_delay(Duration::from_millis(500))
    .available_control_types(vec![ControlType::FillRateBasedControl])
    .provides_forecast(false)
    .provides_power_measurement_types(vec![CommodityQuantity::ElectricPower3PhaseSymmetric])
    .build();

let mut rm = RmSession::new(RmConfig::default(), details);
rm.open(Timestamp::now());

// Everything the session wants to say is waiting here; a driver writes it to a socket.
let hello = rm.poll_transmit().expect("the Resource Manager speaks first");
assert_eq!(hello.kind, MessageKind::Handshake);
# Ok::<(), Box<dyn std::error::Error>>(())
```

Run a complete conversation with no network at all:

```console
$ cargo run --features testing --example battery_rm
$ cargo run --example connect_pair --features connect-client,connect-server
```

## 📦 What you get

**🔒 Acknowledgements that cannot deadlock.** Awaiting an owed `ReceptionStatus` is the
ecosystem's most common deadlock ([`s2-json#22`][22]). `s2-kit` chooses the status inside
`handle_text`, synchronously, and tracks every outstanding one with a deadline. A peer that
never answers produces an event, not a stall.

**🎯 Instructions that arrive resolved.** An instruction names an operation mode and a
factor; `s2-kit` resolves it against the description that was sent, into units, and says
when it *cannot* be carried out:

```text
FRBC.Instruction instr0 on actuator1 → Charging (charge) at factor 0.6,
  ELECTRIC.POWER.3_PHASE_SYMMETRIC 3000 W, filling at 0.0015/s
  ; blocked by Minimum discharge time (cooldown)
```

The unit comes from the `CommodityQuantity`, not a hard-coded `W`: some are litres, grams
or degrees Celsius.
With `RmConfig::scheduling`, the session also holds each one until its `execution_time` and
sends `ACCEPTED`, `STARTED`, `REVOKED` and `REJECTED` itself.

**🔍 Rule identifiers on the wire.** Every failing `ReceptionStatus` carries the rule that
failed, so a refusal is greppable across a fleet:

```json
{"message_type":"ReceptionStatus","subject_message_id":"mx","status":"INVALID_CONTENT",
 "diagnostic_label":"S2-FRBC-003 at /actuator_id: nope is not an actuator of this system"}
```

Where a mistake is common, the refusal names it. From the first run against the official
example battery:

```text
S2-INST-002 at /instruction_id: 8dd19d29-… is the message_id of the instruction whose
id is 2161b5a9-…; instruction_id must be the instruction's own id
```

**⏱️ A whole fleet on one timer.** Both roles implement one `Session` trait, and a
`SessionSet` tells an event loop when to wake next, and for whom. Each session counts
refusals, nacks, ack timeouts and the *slowest* acknowledgement.

**📏 Values a converter can use as they are.** `steps(start)` walks a power envelope, a
power sequence or a forecast with each element's start and end instant. `value_for` looks a
quantity up. `phases` hands over the electric values as sent, with `total` and
`max_per_phase`: `3_PHASE_SYMMETRIC` is already the total, and a set that mixes it with
L1–L3 has none. A step whose end overflows is an error, never a shorter timeline.

**🤝 S2 Connect end to end.** DNS-SD discovery, API version discovery, the challenge–response
bound to the server's certificate, rate limit and mandatory delay in the state machine, a
fresh access token per pairing, two-phase token rotation, long-polling for a Resource
Manager nobody can dial, and an `axum` endpoint whose WebSocket the communication token
opens once and unpairing closes. Tested over real TLS on loopback.

**🔐 Your application's TLS backend.** `s2-kit` never replaces a `rustls` crypto provider
the application installed. Otherwise it bundles exactly one: `ring` (default, no `cmake`)
or `aws-lc-rs` (FIPS, post-quantum).

## 🏗️ Design

**🧩 Sans-I/O.** No sockets, clock or tasks in the protocol core. Every engine takes `now`,
so every timeout and validity window is an ordinary unit test. Drivers are Cargo features.

```text
types → codec → validate → model → session
                                      └──▶ io                (sockets, clock)
connect::proto ──────────────────────────▶ connect::{client, server, discovery}
```

**🔬 `no_std + alloc`.** The core, and S2 Connect's protocol with its cryptography, builds for
`wasm32-unknown-unknown` and `thumbv7em-none-eabihf`, and its unit tests run without `std`.

**⚖️ Representable is not valid.** A proxy must carry a message it would refuse to send, so
the types accept what the schema accepts, the validator judges, and the builders refuse.

**🧱 No third-party type in the public API.** Times are `s2_kit::Timestamp` and `Duration`,
with conversions to `jiff` and `time` behind features, each crate re-exported.

**🔢 Numbers as written.** Values are `f64`. Any decimal of up to 15 significant digits comes
back equal to what the peer wrote, so a converter to whole watts refuses only what was
sent. Decoding works whatever `serde_json` features the rest of the build enables.

**🔀 Both wire profiles.** Every shipping implementation negotiates `0.0.2-beta`, which
differs from `v1.0.0` only in DDBC. `s2-kit` speaks both, offers `v1.0.0` first, and
enforces whichever was negotiated. Matching is exact apart from a leading `v`, because the
two specifications spell the same version `v1.0.0` and `1.0.0`.

## 🎛️ Features

| Feature | Enables |
|---|---|
| `std` *(default)* | The standard library. Without it the crate is `no_std + alloc`. |
| `uuid` *(default)* | `Id::generate()` and friends. |
| `connect` | S2 Connect's protocol as `no_std` state machines: pairing, session initiation, tokens. Implied by the drivers below. |
| `tokio` | `io::Driver`, which pumps a session over any text transport, and a `wss://` WebSocket. Carries `rustls` and the OS trust store. |
| `connect-client` | Pairing and session initiation over `reqwest`/`rustls`, with leaf-fingerprint capture and CA pinning. |
| `connect-server` | An `axum` router for both APIs and the authorised WebSocket, TLS serving, and a self-signed CA helper. |
| `discovery` | DNS-SD advertise and browse of `_s2connect._tcp`, pure Rust (no Avahi). |
| `tls-ring` *(default)* | 🔐 `ring` as the TLS backend: pre-generated assembly, builds with `cc`, no `cmake`. |
| `tls-aws-lc-rs` | 🔐 `aws-lc-rs` instead: rustls's own default, FIPS-certifiable, post-quantum key exchange — at the cost of a vendored BoringSSL and a `cmake` build. |
| `jiff` / `time` | `Timestamp` and `Duration` conversions, with the crate re-exported. |
| `testing` | Fixtures, the two-engine harness, and `.s2log` transcripts read as well as written. |
| `tracing` | A span per session (state, negotiated version) and an event per message, keyed by `message_id`: a refusal in a fleet's logs leads to the exchange and the rule. Never a payload. |
| `schemars` | `JsonSchema` for this crate's own types. |
| `cli` | The `s2-kit` command-line tool. |

A plain `s2-kit` dependency links no TLS: the provider features apply only with `tokio` or a
`connect-*` feature. With `default-features = false` the crate depends on `serde`,
`serde_json`, `bon` and `thiserror`, and nothing else.

## 🖥️ Command-line tool

```console
$ cargo install s2-kit --features cli

$ s2-kit validate message.json
message 1: S2-NUM-004 at /operation_mode_factor: operation mode factor 1.3 is outside [0, 1]
1 message(s) checked against 65 rules: FAILED

$ s2-kit replay session.s2log
   4 cem>rm FRBC.Instruction: S2-FRBC-003 at /actuator_id: nope is not an actuator of this system
   7 rm>cem FRBC.StorageStatus: never answered; no ReceptionStatus names m7
12 line(s), 9 answered, checked against 65 rules: FAILED
```

`validate` judges each message alone. `replay` feeds a recorded conversation from both
directions through `session::Analyzer`, so rules that need history fire too, and reports
answers that differ from this crate's and messages nobody answered. Useful in *other*
implementations' CI.

## ✅ Status

Both specifications are implemented end to end. Pre-1.0: a minor release may break the API;
rule identifiers and errata numbers never change meaning.

Every commit runs the suite on stable, beta and 1.88 (and the unit tests under `no_std`),
clippy `pedantic`, the feature powerset, `wasm32`/`thumbv7em`/`riscv32imac` builds,
rustdoc, `cargo deny` and `cargo semver-checks`. Fuzz targets run locally with
`cargo +nightly fuzz`.

* 📐 **The model is the schema.** Every message, with every optional field set, passes a real
  JSON Schema validator against the vendored official files, and every schema property
  exists in the Rust type.
* 📖 **The standard's own examples.** All 43 messages from the published walkthroughs decode,
  re-encode, validate cleanly and are driven through a session.
* 💬 **The documented conversations**, between two engines on a virtual clock, including lost
  and duplicate acknowledgements, out-of-order messages and blocked timers.
* 🔌 **S2 Connect over a real socket**, through to the communication token opening the
  WebSocket once.
* 📋 **Rule coverage.** Every rule in the catalogue has a case that fires it.
* 🎲 **Properties.** Decoding, validating and feeding a session arbitrary bytes is total;
  timestamps, durations, identifiers, numbers and messages round-trip.
* 🧪 **Fuzzing**, including the S2 Connect bodies an unauthenticated peer reaches.
* 🔗 **Differential against the official crate.** Every `0.0.2-beta` message written here is
  read back through `s2energy`'s model.
* 🤝 **Interoperability.** `cargo xtask interop` talks to the official example Resource
  Managers over a real WebSocket, with every known peer defect pinned.
* 🧱 **Bounded.** Everything an unauthenticated caller sizes has a named cap, and the frame
  cap applies at the WebSocket handshake, before anything is buffered.

## 🐛 Errata

The specification's rough edges are recorded with how each is handled: an `ID` documented
as a UUID but defined as a pattern, swapped control-type descriptions, `NOT_CONTROLABLE`
and `supported_commodites` misspelled on the wire, one version spelled two ways, and more.
Two are in the standard's own examples, which stay verbatim in the fixtures. See the
**[errata](https://hupe1980.github.io/s2-kit/docs/errata/)**.

## 🔗 Related

* [S2 standard documentation](https://docs.s2standard.org/) · [S2 JSON](https://github.com/flexiblepower/s2-json) · [S2 Connect](https://github.com/flexiblepower/s2-connect)
* [`s2energy`](https://crates.io/crates/s2energy) — the official Rust crate
* [`s2-python`](https://pypi.org/project/s2-python/) · [`s2-ruby`](https://github.com/stekker/s2-ruby)
* [S2 Discord](https://discord.com/invite/NyFMEPmuDw)

## ⚖️ Licence

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

[22]: https://github.com/flexiblepower/s2-json/issues/22
