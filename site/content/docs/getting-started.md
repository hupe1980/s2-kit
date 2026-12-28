+++
title = "Getting started"
description = "Install s2-kit, build an S2 Resource Manager session in Rust, and run a complete conversation between both roles without a network."
weight = 10
[extra]
seo_title = "Getting started with S2 in Rust"
+++

```console
$ cargo add s2-kit
```

The default features give you the data model, the codec, the validator and both session
engines, with `std` and identifier generation. Everything that touches a socket is behind
a feature flag; the core is `no_std + alloc` and builds for `thumbv7em-none-eabihf`:

```console
$ cargo add s2-kit --features tokio,connect-client   # a Resource Manager that dials out
$ cargo add s2-kit --no-default-features             # the core: four dependencies, no OS needed
$ cargo add s2-kit --no-default-features --features connect   # plus S2 Connect's protocol
```

## Build a Resource Manager session

A session begins with the resource describing itself: what it is, which control types it
offers, and how long it needs between receiving an instruction and acting on it.

```rust
use s2_kit::prelude::*;

let details = ResourceManagerDetails::builder()
    .resource_id(Id::new_const("battery-1"))
    .roles(vec![Role::new(RoleType::EnergyStorage, Commodity::Electricity)])
    .instruction_processing_delay(Duration::from_millis(500))
    .available_control_types(vec![ControlType::FillRateBasedControl])
    .provides_forecast(false)
    .provides_power_measurement_types(vec![CommodityQuantity::ElectricPower3PhaseSymmetric])
    .build();

let mut rm = RmSession::new(RmConfig::default(), details);
rm.open(Timestamp::now());

let hello = rm.poll_transmit().expect("the Resource Manager speaks first");
assert_eq!(hello.kind, MessageKind::Handshake);
```

No network is involved: `poll_transmit` hands you the bytes, and writing them to a socket
is up to you.

| Constructor | Use for |
|---|---|
| `Id::new_const` | a literal, validated at compile time |
| `Id::parse` | an identifier read at run time; returns a `Result` |
| `Id::generate()` | a fresh UUID |

## Drive a session

Every engine, in both roles, is driven the same way:

```text
session.handle_text(&text, now)       session.poll_transmit()
session.handle_message(message, now)  session.poll_event()
session.handle_timeout(now)           session.poll_timeout()
session.transport_closed()
```

`now` is always a parameter, so timeouts, validity windows and timers are ordinary unit
tests that finish in microseconds.

`poll_timeout` returns when the session next needs waking, or `None` when it needs nothing.

## Run a conversation without a network

The `testing` feature wires two real engines back to back through an in-memory pipe on a
virtual clock:

```rust
use s2_kit::prelude::*;
use s2_kit::testing::Conversation;

let mut c = Conversation::battery();
c.open();

// Every message is acknowledged exactly once.
let sent = c.transcript().iter().filter(|e| e.kind != Some(MessageKind::ReceptionStatus)).count();
let acks = c.transcript().iter().filter(|e| e.kind == Some(MessageKind::ReceptionStatus)).count();
assert_eq!(sent, acks);
```

Or from the command line:

```console
$ cargo run --features testing --example battery_rm
```

## Reading values

The types answer the questions a converter to another protocol asks, without a session:

```rust
use s2_kit::prelude::*;
use s2_kit::types::phases;

// An instruction's envelope, placed in time from its execution time.
# let instruction: pebc::Instruction = serde_json::from_str(r#"{"message_id":"m1","id":"i1",
#   "execution_time":"2026-12-01T11:00:00Z","abnormal_condition":false,"power_constraints_id":"pc1",
#   "power_envelopes":[{"id":"pe1","commodity_quantity":"ELECTRIC.POWER.3_PHASE_SYMMETRIC",
#   "power_envelope_elements":[{"duration":1800000,"upper_limit":0,"lower_limit":-4000}]}]}"#)?;
let quantity = CommodityQuantity::ElectricPower3PhaseSymmetric;
let envelope = instruction.envelope_for(quantity).expect("an envelope");
for step in envelope.steps(instruction.execution_time) {
    let step = step?; // an end beyond the representable range is an error, not a cut
    println!("{} – {}: at least {} W", step.start, step.end, step.element.lower_limit);
}

// `3_PHASE_SYMMETRIC` is the total over three phases. `phases` hands over the values as
// sent; `total` and `max_per_phase` are `f64` arithmetic on them.
assert_eq!(quantity.per_phase(-4_200.0), Some(-1_400.0));
let phases = phases([(CommodityQuantity::ElectricPowerL1, 1_000.0), (CommodityQuantity::ElectricPowerL2, 4_000.0)])
    .expect("per-phase values");
assert_eq!((phases.total(), phases.max_per_phase()), (5_000.0, 4_000.0));
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Connect to a real peer

The `tokio` feature adds a driver that pumps any session over any text transport:

```rust,ignore
let socket = WebSocket::connect("wss://cem.local/s2", Some(token)).await?;
let mut driver = Driver::new(socket);

loop {
    driver.step(&mut rm).await;
    while let Some(event) = rm.poll_event() {
        match event {
            RmEvent::Ready { control_type } => { /* send a system description */ }
            RmEvent::Instruction(i) => { /* i.explanation says what to do */ }
            RmEvent::Closed { .. } => return Ok(()),
            _ => {}
        }
    }
}
```

The driver flushes, waits for the first of {a frame, the session's deadline, the
keep-alive interval}, and feeds the result back in. All decisions are made in the session.

`WebSocket::connect` returns an [`io::Dialled`](https://docs.rs/s2-kit/latest/s2_kit/io/type.Dialled.html),
the name for `WebSocket<MaybeTlsStream<TcpStream>>`. Every dependency whose types reach
the public API is re-exported from the crate root — `s2_kit::tokio_tungstenite`,
`s2_kit::rustls`, `s2_kit::axum`.

`WebSocket::connect` verifies the certificate against the platform trust store. For a LAN
peer whose certificate was pinned during pairing, use `WebSocket::connect_with_policy` —
see [S2 Connect](@/docs/connect.md).

## Where next

- [Validation](@/docs/validation.md) — what the rules check, and why some are warnings.
- [Sessions](@/docs/sessions.md) — acknowledgements, instructions and reconnecting.
- [S2 Connect](@/docs/connect.md) — discovery, pairing and session initiation.
