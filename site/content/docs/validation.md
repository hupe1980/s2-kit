+++
title = "Validation"
description = "How s2-kit validates S2 messages: the three layers of checking, why a rule is an error or a warning, and how rule identifiers make a refusal greppable across a fleet."
weight = 20
+++

A JSON Schema says a message is *shaped* correctly. It cannot say that the named actuator
exists, that a factor is inside the range the device published, or that an instructed
operation mode belongs to that actuator. The standard states those semantic rules in
prose; s2-kit implements them as a **numbered catalogue**, each rule quoting the sentence
it implements and each with a test that fires it. The full list is the
[rule reference](@/reference/rules.md).

## Three layers

Which layer refuses a message determines what the peer is told:

| Layer | Checks | Reception status |
|---|---|---|
| **Codec** | is this JSON, of a known type, matching the schema? | `INVALID_DATA` / `INVALID_MESSAGE` |
| **Intra-message** | is this message self-consistent? | `INVALID_CONTENT` |
| **Cross-message** | is it consistent with what was said earlier? | `INVALID_CONTENT` |

Cross-message rules need memory, so they are marked as needing session context and the
engines supply it.

## Representable is not valid

The Rust types accept everything the schema accepts, including a factor of 1.3 and a
289-element forecast:

1. **A proxy must carry what it would refuse to send.**
2. **Answering `INVALID_CONTENT` requires decoding the message first.**

The types accept, the validator judges, and the builders refuse.

## Errors and warnings

A rule is an **error** only where the standard states a requirement plainly. Where it is
ambiguous, silent or self-contradictory, the rule is a **warning**, and a warning never
refuses traffic.

Example: the heat-pump walkthrough in the S2 documentation sends zero-valued costs with no
currency, while the currency is "mandatory if cost information is published". That rule is
a warning, recorded as erratum E17 in the [errata](@/docs/errata.md).

## Three vantage points

| You have | Use | What fires |
|---|---|---|
| one message, in a file | `Context::empty()` | the intra-message rules: ranges, factors, contiguity, array bounds |
| one side of a live conversation | the session's own context — `RmSession`/`CemSession` do it for you | those, plus everything about what *this side received* |
| the whole conversation | `session::Analyzer` | all of them |

A session's registry holds only what it *received*, so replaying a transcript through one
cannot check instructions against descriptions that side sent. `Analyzer` feeds one
registry from both directions:

```console
$ s2-kit replay session.s2log
   4 cem>rm FRBC.Instruction: S2-FRBC-003 at /actuator_id: nope is not an actuator of this system
   7 rm>cem FRBC.StorageStatus: never answered; no ReceptionStatus names m7
   9 cem>rm FRBC.Instruction: answered OK, s2-kit would answer InvalidContent (S2-NUM-004 at /operation_mode_factor: operation mode factor 1.3 is outside [0, 1])
12 line(s), 9 answered, checked against 65 rules: FAILED
```

Three kinds of finding:

- a message that broke a rule;
- a message **nobody answered**, which `S2J` requires — the deadlock
  [`s2-json#22`](https://github.com/flexiblepower/s2-json/issues/22) describes;
- a `ReceptionStatus` that differs from the one this crate would have sent.

Replay decodes leniently and never stops: a frame that is not S2 is an `S2-MSG-004`
finding.

`S2-ACT-001` and `S2-ACT-002` are warnings because `s2-python` is stricter than the
schema: it refuses an FRBC actuator description that does not publish a power range for
every commodity it claims, or that repeats a commodity.

## What the identifier names

A rule's area names **what the rule is about**, not which control type reached it:

- `previous_operation_mode_id` carries the same sentence in `FRBC.ActuatorStatus`,
  `OMBC.Status` and `DDBC.ActuatorStatus`, so it is one rule, `S2-STATUS-001`.
- A `*.TimerStatus` naming an undeclared timer is `S2-STATUS-002`, not a transition rule.

One identifier, one condition, so fleet-wide counts stay meaningful.

Three rules come from the session engines, because they describe how a message *arrived*:

| Rule | Condition |
|---|---|
| `S2-MSG-004` | it did not decode |
| `S2-MSG-005` | a property the schema does not define was pruned in lenient mode |
| `S2-MSG-006` | your `InboundPolicy` refused it |

`S2-MSG-008` reads the **negotiated wire profile**. The two tagged versions of S2 JSON
differ in one field: `DDBC.SystemDescription.present_demand_rate` is required in
`0.0.2-beta` and absent in `v1.0.0`. The rule checks it on the way *out*; on the way in
the codec refuses the wrong shape. `s2-kit validate --beta` and `s2-kit replay --beta`
select the profile on the command line.

## Rule identifiers on the wire

Every failing `ReceptionStatus` this crate sends carries the rule, a JSON pointer to the
field, and a sentence:

```json
{"message_type":"ReceptionStatus","subject_message_id":"mx","status":"INVALID_CONTENT",
 "diagnostic_label":"S2-FRBC-003 at /actuator_id: nope is not an actuator of this system"}
```

## Refusing your own mistakes

The validator also runs on the way out, so a mistake is caught at the call site:

```rust,ignore
// −6 kW is outside the −4000..0 the inverter published.
let error = cem.instruct(too_much, now).unwrap_err();
// S2-PEBC-006 at /power_envelopes/0/power_envelope_elements/0/lower_limit:
//   -6000 is outside every allowed LowerLimit range for ELECTRIC.POWER.L1
```

Diagnostics spell commodity quantities as on the **wire**, matching the peer's logs.

## From the command line

The validator works on any implementation's output, for example in CI:

```console
$ s2-kit validate message.json
message 1: S2-NUM-004 at /operation_mode_factor: operation mode factor 1.3 is outside [0, 1]
1 message(s) checked against 65 rules: FAILED
```

## Rules against a real peer

`cargo xtask interop` runs this crate's CEM against the official FlexiblePower example
Resource Managers over a real WebSocket. Findings against their traffic:

- `S2-INST-002` — the example battery answers an instruction with an
  `InstructionStatusUpdate` whose `instruction_id` is the instruction's **`message_id`**,
  not its `id`.
- `S2-NUM-002` — the example PV inverter publishes a `LOWER_LIMIT` range of `0 .. -2000`,
  where the schema says the start "**shall** be smaller or equal than the end".
- The battery then aborts the connection, although `INVALID_CONTENT`'s consequence is
  "Message is ignored, proceed if possible".

The interop matrix pins what each peer does.
