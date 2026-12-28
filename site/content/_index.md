+++
title = "s2-kit"
description = "Rust library for the S2 energy flexibility standard (EN 50491-12-2): data model, semantic validator, session engines for Resource Manager and CEM, and S2 Connect."
template = "index.html"

[[extra.faq]]
q = "What is the S2 standard?"
a = "S2 (EN 50491-12-2, internationally IEC 63402-2-2) is the European standard for communicating energy flexibility inside a building. A Resource Manager describes how a device can behave, and a Customer Energy Manager chooses among those options."

[[extra.faq]]
q = "What is the difference between a CEM and a Resource Manager?"
a = "A Resource Manager (RM) represents one device, such as a battery, an EV charger or a heat pump, and publishes its flexibility. The Customer Energy Manager (CEM) talks to all Resource Managers, optimises across them and sends instructions. A Resource Manager may refuse an instruction."

[[extra.faq]]
q = "Which S2 control type fits my device?"
a = "FRBC (fill rate) fits anything that stores: batteries, EVs, heat pumps with a tank. PEBC (power envelope) fits devices that can be limited, such as PV inverters. PPBC (power profile) fits a fixed programme that can be shifted, such as a washing machine. OMBC (operation mode) fits devices that can hold a setting for any length of time, such as a generator, and DDBC (demand driven) fits devices that must meet a demand in more than one way, such as a hybrid heat pump."

[[extra.faq]]
q = "What is S2 Connect?"
a = "S2 Connect is the specification for running S2 over IP networks. It covers discovery with DNS-SD, pairing with a token the user carries from one device to the other, session initiation, and the secure WebSocket that S2 JSON messages travel over."

[[extra.faq]]
q = "How does s2-kit differ from the official s2energy crate?"
a = "s2-kit speaks S2 JSON v1.0.0 as well as 0.0.2-beta, accepts every identifier the schema allows instead of UUIDs only, and adds a semantic validator, a transcript analyzer and session engines for both roles. It reads all 43 messages of the standard's published walkthroughs; s2energy reads 18."

[[extra.faq]]
q = "Does s2-kit run on embedded devices?"
a = "Yes. The core and the S2 Connect protocol are no_std + alloc and build for thumbv7em-none-eabihf, riscv32imac and wasm32. The message model depends on four crates."

[[extra.faq]]
q = "Can I check another S2 implementation with it?"
a = "Yes. The s2-kit command-line tool validates single messages and replays recorded conversations, and names the rule behind every finding. It works on the output of any implementation."
+++

## What s2-kit gives you

<div class="grid">
<div>

### A model checked against the schemas

Rust types for all 36 messages, compared with the official JSON schemas in CI, in both
directions.

</div>
<div>

### A semantic validator

[Numbered rules](@/reference/rules.md) for what JSON Schema cannot say, each with its source.
The rule id travels in every refusal.

</div>
<div>

### Session engines for both roles

Acknowledgements, state table, validity windows, timers and scheduling, without sockets or
a clock of their own.

</div>
<div>

### S2 Connect, client and server

DNS-SD discovery, certificate-bound pairing, token rotation, and an `axum` endpoint through
to the WebSocket.

</div>
<div>

### Tested against other implementations

Every `0.0.2-beta` message is read back through the official crate, and the official example
Resource Managers are driven over a real socket.

</div>
<div>

### Small and portable

Rust 1.88, `no_std + alloc`, `wasm32`. Conversions for `jiff` and `time`. One TLS provider,
or yours.

</div>
</div>

## Quick start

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

- **[Getting started](@/docs/getting-started.md)** — install it and run a conversation
  without a network.
- **[Sessions](@/docs/sessions.md)** and **[S2 Connect](@/docs/connect.md)** — build a
  device or an energy manager.
- **[Validation](@/docs/validation.md)** — check messages and transcripts.
- **[Conformance](@/reference/conformance.md)** — what is implemented, and what is not
  claimed.
