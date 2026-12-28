+++
title = "Errata"
description = "Contradictions, typos and gaps in the S2 JSON and S2 Connect specifications, and how s2-kit handles each one on the wire and in its API."
weight = 50
[extra]
seo_title = "Errata in the S2 JSON and S2 Connect specifications"
+++

Contradictions, typos and gaps in the S2 specifications, and what s2-kit does about each.
The source code and the [rules](@/reference/rules.md) cite them by number.

Where the standard is ambiguous or silent, the rule is a **warning**, and a warning never
refuses traffic.

## Abbreviations

| Citation | Means |
|---|---|
| `S2J` | the [S2 JSON](https://github.com/flexiblepower/s2-json) schemas, v1.0.0 |
| `S2C` | the [S2 Connect](https://github.com/flexiblepower/s2-connect) specification, 1.0.0 |
| `S2C-OAS` | the OpenAPI files of S2 Connect |
| `[s2-json #n]` | an issue on the S2 JSON tracker |

## The list

| # | Where | Defect | What s2-kit does |
|---|---|---|---|
| E1 | `S2J schemas/ID` | Described as "an identifier expressed as a UUID", but defined by the pattern `[a-zA-Z0-9\-_:]{2,64}` (`[s2-json #20]`) | The pattern decides, anchored at both ends. `Id::generate()` makes UUIDs |
| E2 | `S2J schemas/ControlType` | The descriptions of `FILL_RATE_BASED_CONTROL` and `DEMAND_DRIVEN_BASED_CONTROL` are swapped | The API documentation describes each correctly |
| E3 | `S2J messages/PEBC.EnergyConstraint.lower_average_power` | "Must be greater than or equal to lower_average_power", copied from the line above | Read as at most `upper_average_power` (`S2-PEBC-007`) |
| E4 | `S2J schemas/DDBC.OperationMode` | The identifier is spelled `Id` (`[s2-json #15]`) | `Id` on the wire, `id` in Rust |
| E5 | `S2J schemas/DDBC.ActuatorDescription` | `supported_commodites` is misspelled | Misspelled on the wire, `supported_commodities` in Rust |
| E6 | `S2C §State of communication` vs `S2J schemas/RevokableObjects` | The state table lets only the RM send `RevokeObject`, while the revokable objects include instructions, which only a CEM sends | Each side may revoke what it published itself; anything else is refused (`S2-REV-001`) |
| E7 | `S2C §DNS-SD based discovery` | The TXT key is `txtver` in the table and `txtvers` in the example | Writes `txtver=1`, reads both |
| E8 | `S2C §Formal specification and versioning` | Names the file `s2-connect-connection-init.yml`; it is `s2-connect-session-init.yml` | The existing file is used |
| E9 | `S2C §Authentication` vs `S2C-OAS session-init` | The prose calls the WebSocket token `commToken`; the schema has `websocketToken` | The schema's name |
| E10 | `S2J messages/ReceptionStatus` | `subject_message_id` is required, but input without a `message_id` has none to name (`[s2-json #21]`) | The nil UUID, as other implementations send |
| E11 | `S2J messages/InstructionStatusUpdate` | The order of the statuses is not documented (`[s2-json #26]`) | Any order is accepted; a step backwards is a warning (`S2-INST-003`) |
| E12 | `S2J schemas/CommodityQuantity` | Whether `L1`/`L2`/`L3` and `3_PHASE_SYMMETRIC` may appear together is not documented (`[s2-json #25]`) | A warning (`S2-PM-002`) |
| E13 | Versioning | Deployed implementations negotiate `0.0.2-beta`, while the schemas are tagged `v1.0.0`; the two differ in one field and one message, both in DDBC | Both are spoken, and the negotiated one is enforced (`S2-MSG-008`) |
| E14 | `structured-documentation/ReceptionStatusValues.toml` | The text of `INVALID_MESSAGE` ends in a stray "ß" | Left out |
| E15 | `S2J schemas/ControlType` | `NOT_CONTROLABLE` is misspelled | Misspelled on the wire, `NotControllable` in Rust |
| E16 | `S2C §DNS-SD based discovery` | `longpollingUrl` depends on a `deployment` value that the TXT record does not carry | Only LAN endpoints offer long-polling |
| E17 | docs `learn/examples/heat-pump` | Sends costs of zero and no `currency`, which is "mandatory if cost information is published" | A warning (`S2-RMD-002`) |
| E18 | `S2C §2. Calculate clientHmacChallengeResponse` | `requestPairing` answers a challenge the caller chose before the caller has proved anything, so one request allows an offline attack on the token. Four characters fall in seconds | Implemented as specified, because it is normative. Use long tokens; see [S2 Connect](@/docs/connect.md#brute-force) |
| E19 | `S2C-OAS pairing/ConnectionDetails.certificateFingerprint` | Names the **CA** certificate, while the HMAC uses the **leaf** | Separate places: `HmacBinding` takes the leaf, `CommunicationServer::ca` and `Peer` the CA |
| E20 | `S2C-OAS pairing/PairingResponseErrorMessage` | Has no value for the rate limit or for an expired attempt | `503` without a body, and `401` |
| E21 | `S2C-OAS pairing/getNodes` | The list carries no `NodeIdAlias`, although the user types it as part of the pairing code | The client sends the alias and the server resolves it. A user interface cannot show beforehand which device a code belongs to |
| E22 | `S2C §4. HTTPS Client checks clientHmacChallengeResponse` | Tells the client to pin the CA, while the challenge proves only the leaf | The pinned CA is taken from the chain the leaf was verified with, never from another source |
| E23 | `S2C-OAS pairing/PairingAttemptId` | Does not say what happens to an attempt the client abandons | One attempt for each node, with a budget of fifteen seconds. An expired one is a `401` |
| E24 | `S2C §LAN-LAN only interactions` | The subnet check is the only protection of these operations, and the OpenAPI file does not mark them | `router` leaves them out; `lan_router` cannot be built without `LocalSubnets` |
| E25 | `S2C §Versioning of JSON Schema files` vs `S2J messages/Handshake` | The same version is spelled `v1.0.0` in one and `1.0.0` in the other, and both negotiations are exact matches | A leading `v` is ignored when comparing, and nothing else is |
| E26 | docs `learn/examples/ev` and `learn/examples/heat-pump` | Messages name actuators, operation modes and instructions that the same conversation never declares | `session::Analyzer` reports them. The test fixtures keep the examples unchanged |
| E27 | `S2C §Unpairing by the communication server` | Names an operation `initiateConnection`; it is `initiateSession` | `initiateSession` |
| E28 | `S2C-OAS pairing` | `/finalizePairing` has the `operationId` `confirmPairing` | The path is used |
| E29 | `S2C-OAS session-init/confirmAccessToken` | The only `POST` that defines no request body | None is sent |
| E30 | `S2J messages/ResourceManagerDetails.roles` | At most three entries, for three role types and four commodities; the text does not say what several entries mean | Several roles for one commodity are legal; a repeated pair is a warning (`S2-RMD-003`) |
| E31 | `S2C-OAS pairing/ConnectionDetails.certificateFingerprint` | The description names the key `SHA265`; the prose says `SHA256` | `SHA256` |
| E32 | `S2J schemas/CommodityQuantity` | `3_PHASE_SYMMETRIC` is "equally shared among the three phases", which can mean the total or one phase. The structured documentation says "the total power on the three phases" | The total; `CommodityQuantity::per_phase` gives one phase |
| E33 | `S2C §Challenge response process` | Both directions of the challenge-response use the same formula, so a server's challenge can be answered by another node that holds the same token | The server marks its challenges and refuses them from a client; one pairing at a time for each node |
