+++
title = "s2-kit"
description = "The S2 energy flexibility standard (EN 50491-12-2) in Rust: a data model proven against the official JSON schemas, a rule-numbered semantic validator, sans-I/O session engines for both CEM and RM, and S2 Connect from discovery to an authorised WebSocket."
template = "index.html"
+++

## What S2 is

**S2** — formally **EN 50491-12-2**, internationally IEC 63402-2-2 — is the European
standard for communicating *energy flexibility* between a **Customer Energy Manager**
(CEM) and a **Resource Manager** (RM). A battery, an EV charger, a heat pump or a PV inverter
describes **how** it can behave; the energy manager decides **why** it should.

The standard's image is a menu: the resource writes it, the manager orders from it, and the
resource may always refuse. S2 is not a remote control.

<div class="grid">
<div>

### Five control types

Five shapes of flexibility: **PEBC** (stay inside a power envelope), **PPBC** (run this sequence, when
you like), **OMBC** (pick one of these operation modes), **FRBC** (fill a buffer at a
rate), **DDBC** (meet a demand). A heat pump with a hot-water tank is FRBC; a washing
machine is PPBC.

</div>
<div>

### Two specifications

**S2 JSON** is the data model and protocol: 36 messages, control-type selection, reception
statuses, revocation, validity windows, timers. **S2 Connect** is discovery, pairing, and
an authorised WebSocket.

</div>
<div>

### Why a library

Other implementations stop at *parse, acknowledge, dispatch*, and every application
rebuilds the state table, revocation, timers, instruction resolution and scheduling,
each differently.

</div>
</div>

## What s2-kit gives you

<div class="grid">
<div>

### A model that is provably the wire

Hand-written types, **proven against the official JSON schemas in CI, in both
directions**, with every field the standard documents present.

</div>
<div>

### A semantic validator

Numbered rules, each quoting the sentence it implements and fired by a test. The rule id
travels in every failing `ReceptionStatus`, and `s2-kit replay` runs the catalogue over a
recorded conversation.

</div>
<div>

### Session engines for both roles

Sans-I/O: no sockets, clock or tasks. Every engine takes `now`, so every timeout and
validity window is an ordinary unit test.

</div>
<div>

### S2 Connect, end to end

DNS-SD discovery, the HMAC challenge–response bound to the certificate, per-pairing
tokens with two-phase rotation, and an `axum` endpoint through to the WebSocket, tested
over real TLS.

</div>
<div>

### Tested against implementations it did not write

The official crate is linked and round-tripped against; the official example Resource
Managers are talked to over a real socket. The official crate cannot read 25 of the 43
messages in the standard's own walkthroughs; `s2-kit` reads all of them.

</div>
<div>

### Fits your stack

Rust 1.88, `no_std + alloc`, `wasm32`. The message model alone depends on four crates.
Times convert to `jiff` 1 and `time`. Exactly one TLS provider, or yours. Decimals of up
to 15 digits come back as written.

</div>
</div>

## Ten lines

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

// Everything the session wants to say is waiting here; a driver writes it to a socket.
let hello = rm.poll_transmit().expect("the Resource Manager speaks first");
assert_eq!(hello.kind, MessageKind::Handshake);
```

## Where to go next

- **[Get started](@/docs/getting-started.md)** — install it and run a conversation with no
  network at all.
- **[Guide](@/docs/_index.md)** — validation, sessions, and S2 Connect explained.
- **[Rule catalogue](@/reference/rules.md)** — every rule and its source.
- **[Conformance](@/reference/conformance.md)** — what is implemented, and what is not
  claimed.
- **[Errata](@/docs/errata.md)** — the rough edges found in the specification, and how
  they are handled.
