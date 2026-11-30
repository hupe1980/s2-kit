+++
title = "Sessions"
description = "The S2 session engines in s2-kit: synchronous acknowledgements that cannot deadlock, resolved instructions, validity windows and timers, and driving a whole fleet from one timer."
weight = 30
+++

S2 is not request/response. Both sides send when they have something to say, every
message must be acknowledged, and state accumulates: the active control type, the
descriptions in force, outstanding instructions, timers blocking transitions.

`RmSession` and `CemSession` hold that state. Both are built on one core, so a CEM and an
RM from this crate can be wired back to back in memory.

## Acknowledgements cannot deadlock

S2 requires a `ReceptionStatus` for every message except a `ReceptionStatus`. An
implementation that *awaits* the acknowledgement it owes can deadlock.

s2-kit chooses the status **inside `handle_text`**, synchronously, from the codec, the
state table and the validator. Nothing is held across an `await`. Every message sent
enters a ledger with a deadline; the matching acknowledgement resolves it, and a passed
deadline produces an **event**, not a stall.

## Instructions arrive resolved

An instruction names an operation mode by identifier and gives a factor between zero and
one. The engine resolves it against the system description sent earlier:

```text
FRBC.Instruction instr0 on actuator1 → Charging (charge) at factor 0.6,
  ELECTRIC.POWER.3_PHASE_SYMMETRIC 3000 W, filling at 0.0015/s
```

The unit comes from the quantity (`CommodityQuantity::unit()`): `HEAT.TEMPERATURE` is
degrees Celsius, not a power.

It also says when an instruction *cannot* be carried out:

```text
… ; blocked by Minimum discharge time (cooldown)
```

## Instructions on time

An instruction carries an `execution_time`: "when to start; in the past means as soon as
possible". By default the Resource Manager hands it over on receipt as
`RmEvent::Instruction`. With `RmConfig::default().scheduling(96)` the session keeps the
schedule instead:

- `ACCEPTED` on receipt; `STARTED` and `RmEvent::Due` when it is due.
- `REVOKED` when the CEM revokes one still waiting.
- `REJECTED` and `RmEvent::InstructionRejected` beyond the bound.
- Cleared on `SelectControlType` and on close.

`poll_timeout` includes the next due time.

## What the engine remembers

- **The state table.** `S2C` says what may be sent when. The engine refuses outbound
  messages at the call site and answers inbound ones with `INVALID_CONTENT`. One extra
  row: on a bare-WebSocket session, nothing but the `Handshake` crosses before the
  handshake completes, because no schema has been agreed. A session opened
  `pre_negotiated` (what S2 Connect gives you) skips that row.
- **Validity windows.** A description with a future `valid_from` is scheduled and takes
  effect at that moment; `poll_timeout` returns it.
- **Timers.** A blocked transition is reported with the timer's name. Timers are keyed by
  **actuator and timer**, since a timer identifier is unique only within its actuator.
- **Revocation.** Withdrawn objects stop being valid references. A system description has
  no `id`, so its `message_id` stands in — withdrawing one you have already replaced
  leaves the replacement alone.

All of it is bounded: 4096 tracked identifiers, and 16 descriptions queued for a future
`valid_from` (whole messages, not identifiers).

## Driving a fleet

A Customer Energy Manager talks to every flexible device in a building. A `SessionSet`
gives the event loop one deadline for all of them:

```rust
use s2_kit::prelude::*;
use s2_kit::session::SessionSet;

let mut fleet: SessionSet<String, CemSession> = SessionSet::new();
fleet.insert("battery".into(), CemSession::new(CemConfig::default()));
fleet.insert("heatpump".into(), CemSession::new(CemConfig::default()));
fleet.open_all(Timestamp::now());

// One deadline for the whole fleet, and one sweep that serves every session due.
if let Some(deadline) = fleet.poll_timeout() {
    fleet.handle_timeout(deadline);
}
// The key is cloned, so a drain can be acted on: write the frame to the socket you
// look up by that key, or close the session that just emitted it.
for (device, out) in fleet.drain_transmit() {
    let _ = fleet.get_mut(&device);
    let _ = out;
}
```

Both roles implement the `Session` trait, so a gateway fronting many devices and a manager
driving many are the same code.

## Metrics

`stats()` exposes counters for operators:

```rust,ignore
let stats = session.stats();
metrics.gauge("s2.refused", stats.refused);
metrics.gauge("s2.nacked", stats.nacked);
metrics.gauge("s2.ack_timeouts", stats.ack_timeouts);
// The slowest round trip, not the mean: a mean hides the one peer that takes four seconds.
metrics.gauge("s2.ack_latency_max_ms", stats.ack_latency_max_ms);
```

The *sum* of round trips is stored, so it can be added up across a fleet;
`mean_ack_latency_ms()` is derived from it.

## Reconnecting

`Closed { reconnect_after }` is the delay `S2C §Reconnection strategy` prescribes,
already randomised with `std`. Without `std` it is the `Backoff` ceiling, and
`Backoff::delay` draws from it. A session covers one connection, so pass the attempt
number in:

```rust,ignore
let mut attempt = 0;
loop {
    let mut rm = RmSession::new(RmConfig::default().after_failed_attempts(attempt), details.clone());
    // …run it…
    // Reached `Connected`? reset. Never got there? one more.
    attempt = if reached_connected { 0 } else { attempt + 1 };
}
```

Without it every close recommends at most two seconds.

## An idle session goes quiet

A session that is never spoken to again reaches a state where `poll_timeout` returns
`None`, and its deadlines never go backwards. Both properties are tested by driving each
engine from nothing but its own clock.

## Performance

On an M-series laptop, per message:

| | small (`FRBC.StorageStatus`) | large (10-mode `FRBC.SystemDescription`) |
|---|---|---|
| decode | 0.40 µs | 6.9 µs |
| validate | 0.07 µs | 5.4 µs |
| encode | 0.09 µs | 2.0 µs |
| **`handle_text` end to end** | **1.1 µs** | |

A full handshake is 12 µs.
