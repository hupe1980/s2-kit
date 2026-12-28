# s2-kit

[![crates.io](https://img.shields.io/crates/v/s2-kit)](https://crates.io/crates/s2-kit)
[![docs.rs](https://img.shields.io/docsrs/s2-kit)](https://docs.rs/s2-kit)
[![license](https://img.shields.io/crates/l/s2-kit)](#licence)

**⚡ The S2 energy flexibility standard (EN 50491-12-2) in Rust.**

S2 lets a **Resource Manager** (RM) — the software of a battery, an EV charger, a heat pump
or a PV inverter — tell a **Customer Energy Manager** (CEM) how the device can behave. The
CEM picks among those options, and the RM may always refuse.

`s2-kit` implements both open specifications, for both roles:

* **S2 JSON v1.0.0** — the 36 messages, their validation and the protocol around them.
  `0.0.2-beta`, which deployed implementations negotiate, is spoken too.
* **S2 Connect 1.0.0** — discovery, pairing, session initiation and the secure WebSocket.

```console
$ cargo add s2-kit
```

Rust 1.88 or later. The core is `no_std + alloc`.

📖 **[Guide](https://hupe1980.github.io/s2-kit/docs/)** ·
[API reference](https://docs.rs/s2-kit) ·
[Rule catalogue](https://hupe1980.github.io/s2-kit/reference/rules/) ·
[Conformance](https://hupe1980.github.io/s2-kit/reference/conformance/) ·
[Errata](https://hupe1980.github.io/s2-kit/docs/errata/) ·
[Changelog](CHANGELOG.md)

## 🚀 Quick start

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

Two examples to run:

```console
$ cargo run --example battery_rm --features testing                          # no network
$ cargo run --example connect_pair --features connect-client,connect-server  # TLS on loopback
```

## 📦 What you get

* **📐 A data model checked against the official schemas**, in both directions, in CI. Times
  convert to `jiff` and `time`; decimals of up to 15 digits come back as sent.
* **📋 A semantic validator.** Numbered rules for what JSON Schema cannot say, each with its
  source in the standard. The rule travels in the refusal:

  ```json
  {"message_type":"ReceptionStatus","subject_message_id":"mx","status":"INVALID_CONTENT",
   "diagnostic_label":"S2-FRBC-003 at /actuator_id: nope is not an actuator of this system"}
  ```

* **⚙️ Session engines for RM and CEM.** They acknowledge every message synchronously,
  enforce the state table, track validity windows and timers, and can hold an instruction
  until its `execution_time`. Sans-I/O: every call takes `now`, so a timeout is a unit test.
* **🎯 Instructions that arrive resolved**, with units and with what stands in the way:

  ```text
  FRBC.Instruction instr0 on actuator1 → Charging (charge) at factor 0.6,
    ELECTRIC.POWER.3_PHASE_SYMMETRIC 3000 W, filling at 0.0015/s
    ; blocked by Minimum discharge time (cooldown)
  ```

* **🤝 S2 Connect, client and server.** DNS-SD, pairing bound to the server's certificate,
  token rotation, long-polling, an `axum` endpoint. TLS 1.3 only, with your application's
  `rustls` provider or a bundled one.
* **🔍 A transcript analyzer.** `s2-kit replay` runs the rules over a recorded conversation
  between any two implementations.

## 🔀 How it differs from `s2energy`

[`s2energy`](https://crates.io/crates/s2energy) is the official Rust crate.

| | `s2-kit` | `s2energy` |
|---|---|---|
| S2 JSON versions | `v1.0.0` and `0.0.2-beta` | `0.0.2-beta` |
| Identifiers | any `ID` the schema allows | UUIDs only |
| The 43 messages of the standard's walkthroughs | reads 43 | reads 18 |

A test links `s2energy`, counts the last row, and reads every `0.0.2-beta` message written
here back through its model.

## 🎛️ Features

| Feature | Enables |
|---|---|
| `std` *(default)* | The standard library. Without it the crate is `no_std + alloc`. |
| `uuid` *(default)* | `Id::generate()` and friends. |
| `connect` | S2 Connect's protocol as `no_std` state machines. Implied by the drivers below. |
| `tokio` | `io::Driver`, which pumps a session over any text transport, and a `wss://` WebSocket. |
| `connect-client` | Pairing and session initiation over `reqwest`. |
| `connect-server` | An `axum` router for both APIs and the WebSocket, TLS serving, and a local CA. |
| `discovery` | DNS-SD advertise and browse, pure Rust. |
| `tls-aws-lc-rs` *(default)* | `aws-lc-rs` as the bundled TLS cryptography, with post-quantum key exchange. |
| `tls-ring` | `ring` instead, for targets that `aws-lc-rs` does not build for. |
| `jiff` / `time` | `Timestamp` and `Duration` conversions, with the crate re-exported. |
| `testing` | Fixtures, a two-engine harness and a transcript reader. |
| `tracing` | A span per session and an event per message, keyed by `message_id`. Never a payload. |
| `schemars` | `JsonSchema` for this crate's own types. |
| `cli` | The `s2-kit` command-line tool. |

A plain `s2-kit` dependency links no TLS: the provider features apply only with `tokio` or a
`connect-*` feature. With `default-features = false` the crate depends on `serde`,
`serde_json`, `bon` and `thiserror`, and nothing else.

## 🖥️ Command-line tool

It checks the output of any S2 implementation, for example in CI:

```console
$ cargo install s2-kit --features cli

$ s2-kit validate message.json
message 1: S2-NUM-004 at /operation_mode_factor: operation mode factor 1.3 is outside [0, 1]
1 message(s) checked against 70 rules: FAILED

$ s2-kit replay session.s2log
   4 cem>rm FRBC.Instruction: S2-FRBC-003 at /actuator_id: nope is not an actuator of this system
   7 rm>cem FRBC.StorageStatus: never answered; no ReceptionStatus names m7
12 line(s), 9 answered, checked against 70 rules: FAILED
```

`validate` judges each message alone; `replay` also applies the rules that need history.

## ✅ Status

Both specifications are implemented for both roles; the
[conformance statement](https://hupe1980.github.io/s2-kit/reference/conformance/) lists what
is covered, how it is tested and what is not claimed. Before 1.0 a minor release may break
the API. Rule identifiers and errata numbers keep their meaning. To report a vulnerability,
see [SECURITY.md](SECURITY.md).

## 🔗 Related

* [S2 documentation](https://docs.s2standard.org/) · [S2 JSON](https://github.com/flexiblepower/s2-json) · [S2 Connect](https://github.com/flexiblepower/s2-connect)
* [`s2-python`](https://pypi.org/project/s2-python/) · [`s2-ruby`](https://github.com/stekker/s2-ruby)
* [S2 Discord](https://discord.com/invite/NyFMEPmuDw)

## ⚖️ Licence

[Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
