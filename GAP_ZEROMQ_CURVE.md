# Gap — Provisioning ZeroMQ CURVE keys in embedded Rust applications

## What is missing

With mq-bridge 2.1.0 and `zeromq-omq`, an application can configure encrypted REQ/REP sockets entirely through mq-bridge when it already has Z85 keys. An application that creates its own device identity still needs a key provider. Guitar Pal currently declares `omq-tokio` directly for that purpose.

Cargo resolves one copy of `omq-tokio 0.44.0` for both crates. Removing the direct declaration would simplify version management and isolate consumers from backend changes. It would not by itself shrink the binary.

## Evidence

- [ZeroMqCurveConfig](src/models/configs.rs#L2022) accepts a secret key, the server public key and allowed client keys as strings.
- [The omq adapter](src/endpoints/zeromq/omq.rs#L54) parses the secret and derives the public key internally. Its key parsers are private. [The test helper](src/endpoints/zeromq/omq.rs#L858) already generates a keypair.
- [The public endpoint module](src/endpoints/zeromq.rs#L23) exports the consumer and publisher. It exposes no key provisioning API.

Guitar Pal uses the backend directly in two files under `rust/guitar_pal/src/remote/`.

| Call site | Current operation | Why it matters |
|---|---|---|
| `pairing.rs:48–58` | `CurveKeypair::generate()`, `CurveSecretKey::from_z85`, `derive_public()`, `to_z85()` | Generate an identity once, store only the secret, and recover the same public key after restart. |
| `pairing.rs:87`, `transport.rs:69` | `CurvePublicKey::from_z85` | Reject malformed invitations and client keys before saving a pairing. |
| `transport.rs:24,94` | `keys.0.to_z85()` | Supply the existing config fields. This conversion disappears if the app stores the encoded value. |

The endpoint constructors already parse key material. Early public-key validation is useful because pairing completes before the normal endpoint starts. Parsing a key alone does not establish trust. The application still owns enrollment and authorization.

## Proposed minimal API

Expose three helpers under `mq_bridge::endpoints::zeromq::curve` only with `zeromq-omq`.

```rust
pub fn generate_secret_z85() -> String;
pub fn public_from_secret_z85(secret: &str) -> anyhow::Result<String>;
pub fn validate_public_z85(public: &str) -> anyhow::Result<()>;
```

Delegate to the existing omq implementation. Accept literal keys here and keep environment variable resolution in endpoint configuration. Never include secret material in errors. Keep storage, QR codes, pairing tokens and access policy in the application.

A direct re-export of the three omq key types would require less code but expose the backend's types and version in mq-bridge's public API. Keeping the current direct dependency is also reasonable if no other consumer needs these helpers.

## Acceptance checks

- A Rust consumer depending only on mq-bridge with `zeromq-omq` can generate two identities, reload their secrets, derive the same public keys and configure an authenticated REQ/REP exchange.
- Reject malformed Z85 input without leaking secrets. Verify that a client outside the allowlist cannot exchange messages.
- Keep existing socket configuration, wire format, per-message work and builds without `zeromq-omq` unchanged. Add no dependencies.
