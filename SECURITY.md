# Security policy

## Reporting a vulnerability

Report it privately through GitHub: **[Report a vulnerability](https://github.com/hupe1980/s2-kit/security/advisories/new)**.
Please do not open a public issue.

Useful in a report: the version, the enabled features, and a message, a transcript (`.s2log`)
or a request that shows the problem. Remove pairing and access tokens first.

## Supported versions

Before 1.0, fixes go into the latest release only.

## Threat model

`s2-kit` parses input from the network and, with the `connect` features, authenticates peers.

| Attacker | Can | Held by |
|---|---|---|
| Unauthenticated, on the LAN | reach the pairing and session endpoints, answer mDNS queries, present any certificate | the pairing token in a two-way HMAC bound to the server's leaf certificate; caps on connections, bodies, tables and time (`connect::server::Limits`) |
| Unauthenticated, on the WAN | reach a public endpoint, replay a captured request | public PKI, TLS 1.3 only, single-use communication tokens, access tokens replaced at every session initiation |
| A paired peer | send any S2 JSON message | size caps before parsing, the validator, state checks, bounded registries |

A crash, a hang, unbounded memory, an authentication bypass or a leaked secret caused by any
of these three is a vulnerability.

### Not covered

* **A short pairing token against an offline attack.** S2 Connect answers a caller's
  challenge before the caller has proved anything, so one exchange lets an attacker test
  tokens offline. The specification allows four characters; use a long random token.
* A compromised device, or a compromised user who hands over the pairing token.
* Denial of service by traffic volume.
* Revoking a certificate on the LAN: S2 Connect defines no way. Unpair and pair again.
* How the application stores tokens and the CA key of a LAN endpoint: that is yours to
  implement.

## What the project does

* `unsafe` is forbidden in this crate. The TLS provider below it (`aws-lc-rs` or `ring`)
  contains C and assembly.
* `cargo deny` checks advisories, licences and sources in CI, for the crate and for its fuzz
  targets.
* Every parser an unauthenticated peer can reach has a fuzz target, run locally.
