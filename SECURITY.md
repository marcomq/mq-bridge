# Security Policy

## Reporting a vulnerability

Please report suspected vulnerabilities privately via
[GitHub Security Advisories](https://github.com/marcomq/mq-bridge/security/advisories/new)
rather than opening a public issue.

## Supply-chain checks

`cargo deny check` runs in CI ([deny.toml](deny.toml)). Licenses, bans, and
sources are hard-gated; advisories run as an informational step, for the reasons
explained below.

## Known advisories and why they do not (mostly) affect mq-bridge

Running `cargo audit` against this repository reports findings. **Most of them
are not reachable in mq-bridge**, and the rest are narrower than the raw output
suggests. This section records the analysis so you do not have to redo it.

Two structural points come first, because they explain most of the gap between
the tool output and the real exposure:

1. **`cargo audit` and `cargo deny` read `Cargo.lock`, which is feature-blind.**
   Almost every transport in this crate sits behind an optional Cargo feature.
   A finding attributed to, say, the AWS SDK is not compiled at all in a
   Kafka-only or Postgres-only build. The table below therefore states status
   *per feature*.
2. **A crate appearing in the tree is not the same as its vulnerable code being
   used.** In one case below, a dependency pulls in an affected crate purely to
   name a type in an error enum, while the actual cryptographic work happens in
   a different, patched version.

### Current status

| Advisory | Crate / path | Feature | Status |
| --- | --- | --- | --- |
| [RUSTSEC-2026-0104](https://rustsec.org/advisories/RUSTSEC-2026-0104) | `rustls-webpki 0.102.8` via crates.io `rumqttc` | `mqtt` | **Not affected** — CRL code path never invoked |
| [RUSTSEC-2026-0049](https://rustsec.org/advisories/RUSTSEC-2026-0049) | `rustls-webpki 0.102.8` via crates.io `rumqttc` | `mqtt` | **Not affected** — CRL code path never invoked |
| [RUSTSEC-2026-0098](https://rustsec.org/advisories/RUSTSEC-2026-0098) | `rustls-webpki 0.102.8` via crates.io `rumqttc` | `mqtt` | **Not affected with this repository's lock file** (validation runs on `0.103.16`). crates.io consumers must resolve the `rustls-webpki` used by `rustls` to `0.103.12` or later |
| [RUSTSEC-2026-0099](https://rustsec.org/advisories/RUSTSEC-2026-0099) | `rustls-webpki 0.102.8` via crates.io `rumqttc` | `mqtt` | **Not affected with this repository's lock file** (validation runs on `0.103.16`). crates.io consumers must resolve the `rustls-webpki` used by `rustls` to `0.103.12` or later |
| [RUSTSEC-2026-0382](https://rustsec.org/advisories/RUSTSEC-2026-0382) | `rustls-webpki 0.102.8` via crates.io `rumqttc` | `mqtt` | **Not affected with this repository's lock file** (validation runs on `0.103.16`). crates.io consumers must resolve the `rustls-webpki` used by `rustls` to `0.103.16` or later |
| [RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620) | `curve25519-dalek 4` via `async-nats` → `nkeys` | `nats-nkeys` (opt-in) | **Only with `nats-nkeys`**, which no release build and not `full` turn on; `nats` alone leaves `nkeys` out |
| [RUSTSEC-2025-0057](https://rustsec.org/advisories/RUSTSEC-2025-0057) | `fxhash` via `sled 0.34` | `sled`, `dedup` | Unmaintained only, no vulnerability |
| [RUSTSEC-2024-0384](https://rustsec.org/advisories/RUSTSEC-2024-0384) | `instant` via `sled 0.34` → `parking_lot 0.11` | `sled`, `dedup` | Unmaintained only, no vulnerability |
| [RUSTSEC-2025-0134](https://rustsec.org/advisories/RUSTSEC-2025-0134) | `rustls-pemfile` (direct + `rumqttc`) | `amqp`, `nats`, `mqtt`, `http` | Unmaintained only, no vulnerability |

Each row applies only to the features listed for it: a build that enables none of
a row's features does not compile that finding's code. `rustls-pemfile` is the
broadest — it is pulled in by `amqp`, `nats`, `mqtt`, and `http` alike.

### Detail: the `rustls-webpki` advisories

This repository's lock files contain no affected version, because
`[patch.crates-io]` in `Cargo.toml` pins a `rumqttc` revision that uses
`rustls-webpki 0.103`. Cargo does not apply that patch to projects that depend
on mq-bridge from crates.io, so with feature `mqtt` they still resolve
`rumqttc 0.25.1` → `rustls-webpki 0.102.8` and their own audit tools report
these advisories. The published `rumqttc` declares this dependency but uses exactly one
item from it: the `webpki::Error` variant in its own error enum (`src/tls.rs:42`
is the only reference to `webpki` in the crate). All certificate validation on
the MQTT path runs through `tokio-rustls 0.26` → `rustls 0.23` →
`rustls-webpki 0.103.x`. This repository's lock file resolves that to `0.103.16`,
which is patched for all five advisories. **Not affected.** Consumers use their
own lock file, so they need `0.103.16` or later on this path to be covered too.

Every other TLS path, including the AWS SDK (feature `aws`), now validates on
`rustls 0.23` → `rustls-webpki 0.103.16`. The former legacy `rustls 0.21` →
`rustls-webpki 0.101.7` path, which was reachable for RUSTSEC-2026-0098 and
RUSTSEC-2026-0099, is no longer in the dependency tree.

### Detail: the unmaintained crates

None of these carry a known vulnerability; RustSec flags them as unmaintained.

- **`fxhash`, `instant`** arrive through `sled 0.34`, used by the deduplication
  store. They resolve when `sled` updates its own dependencies.
- **`rustls-pemfile`** is a direct dependency of mq-bridge as well as of
  `rumqttc`. It is superseded by pemfile support in `rustls-pki-types`.
  Migrating the direct dependency is tracked as a follow-up.

### Keeping this current

[deny.toml](deny.toml) carries these advisories as `[advisories].ignore`
entries, each with its reasoning inline, so suppressions and justifications
cannot drift apart. When an advisory is added, removed, or changes status,
update both files together.

The two tools do not report identically. `cargo deny` is configured with
`unmaintained = "workspace"`, which surfaces unmaintained crates only when we
depend on them directly — so the transitive `fxhash` and `instant` advisories
need no entry there. `cargo audit` applies no such filter and does report them.
Both are covered in the table above so either tool leads to the same answer.
