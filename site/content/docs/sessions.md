+++
title = "Sessions"
description = "Run an S2 session as Resource Manager or CEM in Rust: acknowledgements, resolved and scheduled instructions, validity windows, timers and reconnecting."
weight = 30
[extra]
seo_title = "S2 sessions in Rust: Resource Manager and CEM"
+++

S2 is not request/response. Both sides send when they have something to say, every
message must be acknowledged, and state accumulates: the active control type, the
descriptions in force, outstanding instructions, timers blocking transitions.

`RmSession` and `CemSession` hold that state. Both are the same engine, `Session<Role>`, so
a CEM and an RM from this crate can be wired back to back in memory.

## Acknowledgements cannot deadlock

S2 requires a `ReceptionStatus` for every message except a `ReceptionStatus`. An
implementation that *awaits* the acknowledgement it owes can deadlock.

s2-kit chooses the status **inside `handle_text`**, synchronously, from the codec, the
state table and the validator. Nothing is held across an `await`. Every message sent
enters a ledger with a deadline; the matching acknowledgement resolves it, and a passed
deadline produces an **event**, not a stall. An answer that comes late still counts.

A refused message has no effect: what it published is withdrawn, and what it replaced is
back in force. After `TEMPORARY_ERROR` the same message may be sent again.

To refuse a message on your own grounds, such as a full disk, set a policy:

```rust
use s2_kit::prelude::*;

let mut cem = CemSession::new(CemConfig::default());
cem.set_inbound_policy(|message: &Message| {
    let busy = matches!(message, Message::PowerForecast(_));
    busy.then(|| Refusal::Temporary("storage is busy".into()))
});
```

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
- `REJECTED` and `RmEvent::InstructionRejected` beyond the bound, or when the instruction
  can no longer be carried out once it is due.
- `ABORTED` for those still waiting when the CEM selects another control type.

`poll_timeout` includes the next due time.

## What the engine remembers

- **The state table.** `S2C` says what may be sent when. The engine refuses outbound
  messages at the call site and answers inbound ones with `INVALID_CONTENT`. One extra
  row: on a bare-WebSocket session, nothing but the `Handshake` crosses before the
  handshake completes, because no schema has been agreed. A session opened
  `pre_negotiated` (what S2 Connect gives you) skips that row.
- **Validity windows.** A description with a future `valid_from` is scheduled and takes
  effect at that moment; `poll_timeout` returns it. What is due always runs before the next
  message is judged.
- **Timers.** A blocked transition is reported with the timer's name. Timers are keyed by
  **actuator and timer**, since a timer identifier is unique only within its actuator.
- **The control type.** Descriptions, constraints and timers belong to the active control
  type and are forgotten when it changes.
- **Revocation.** Only the side that published an object can withdraw it. A system description has
  no `id`, so its `message_id` stands in — withdrawing one you have already replaced
  leaves the replacement alone.

All of it is bounded: 64 constraints or profiles of a kind, 16 descriptions waiting for
their `valid_from`, 1024 identifiers. Expired constraints and profiles go first.

## When the connection ends

`Closed` is always the last event. Its `control_type` is the one that was active. S2 leaves
it to the device what to do without a manager, so this is where a Resource Manager applies
its own fail-safe: a safe operation mode, or the limits it falls back to.

## Driving a fleet

One session is one resource. A Customer Energy Manager keeps one per device and wakes at
the earliest deadline:

```rust
use std::collections::BTreeMap;
use s2_kit::prelude::*;

let mut fleet: BTreeMap<&str, CemSession> = BTreeMap::new();
fleet.insert("battery", CemSession::new(CemConfig::default()));
fleet.insert("heat pump", CemSession::new(CemConfig::default()));

let now = Timestamp::now();
for session in fleet.values_mut() {
    session.open(now);
}
let next_wake = fleet.values().filter_map(CemSession::poll_timeout).min();
assert!(next_wake.is_some_and(|at| at > now));
```

With `tokio`, one `io::Driver` per device in its own task does the same.

## A connection with `tokio`

`io::Driver` pumps a session over any `TextTransport`. `step` may be dropped at any await
without losing or repeating a frame, so it can sit in a `select!` beside your own work.
Every write has a deadline, and whatever ends the connection arrives as `Closed`:

```rust,ignore
loop {
    tokio::select! {
        () = driver.step(&mut session) => {}
        _ = measurements.tick() => { session.send(measurement(), Timestamp::now())?; }
    }
    while let Some(event) = session.poll_event() {
        if let RmEvent::Closed { reconnect_after, .. } = event {
            return Ok(reconnect_after);
        }
    }
}
```

The `battery_service` example is a complete Resource Manager built this way, with
reconnection.

## Metrics

`stats()` exposes counters for operators:

```rust,ignore
let stats = session.stats();
metrics.gauge("s2.refused", stats.refused);
metrics.gauge("s2.nacked", stats.nacked);
metrics.gauge("s2.ack_timeouts", stats.ack_timeouts);
// The slowest round trip. For the mean, see `mean_ack_latency_ms()`.
metrics.gauge("s2.ack_latency_max_ms", stats.ack_latency_max_ms);
```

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

## Keep identifiers stable

Give actuators, operation modes and timers the same `id` every time you describe the same
device. The standard does not ask for it, but a manager that learns how a mode behaves can
keep what it learned across reconnects.

## Performance

On an M-series laptop, per message:

| | small (`FRBC.StorageStatus`) | large (10-mode `FRBC.SystemDescription`) |
|---|---|---|
| decode | 0.15 µs | 3.3 µs |
| validate | under 0.01 µs | 0.25 µs |
| encode | 0.09 µs | 2.0 µs |
| **`handle_text` end to end** | **0.66 µs** | |

A full handshake is 9 µs.
