//! CURVE key provisioning for applications that create their own identity, as Z85
//! strings that fit [`ZeroMqCurveConfig`](crate::models::ZeroMqCurveConfig) as-is.
//!
//! These take literal keys; `${env:VAR}` stays a matter of the endpoint config.
//! Errors never contain the key. A key that parses is not yet trusted: enrollment
//! and authorization (`allowed_clients`) stay with the application.

use anyhow::anyhow;
use omq_tokio::{CurveKeypair, CurvePublicKey, CurveSecretKey};

/// A new random secret key. Store only this; [`public_from_secret_z85`] recovers
/// the public key.
pub fn generate_secret_z85() -> String {
    CurveKeypair::generate().secret.to_z85()
}

/// The public key that belongs to `secret`.
pub fn public_from_secret_z85(secret: &str) -> anyhow::Result<String> {
    CurveSecretKey::from_z85(secret.trim())
        .map(|secret| secret.derive_public().to_z85())
        .map_err(|_| anyhow!("CURVE secret key is not a Z85-encoded key (40 characters)"))
}

/// Checks that `public` is a Z85-encoded public key, e.g. before saving a pairing.
pub fn validate_public_z85(public: &str) -> anyhow::Result<()> {
    CurvePublicKey::from_z85(public.trim())
        .map(|_| ())
        .map_err(|_| anyhow!("CURVE public key is not a Z85-encoded key (40 characters)"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CanonicalMessage;
    use crate::endpoints::zeromq::{ZeroMqOmqConsumer, ZeroMqOmqPublisher};
    use crate::models::{ZeroMqConfig, ZeroMqCurveConfig, ZeroMqSocketType};
    use crate::traits::{MessageConsumer, MessageDisposition, MessagePublisher, SentBatch};
    use std::sync::atomic::{AtomicU16, Ordering};
    use std::time::Duration;

    static NEXT_PORT: AtomicU16 = AtomicU16::new(5920);

    fn next_url() -> String {
        format!(
            "tcp://127.0.0.1:{}",
            NEXT_PORT.fetch_add(1, Ordering::Relaxed)
        )
    }

    #[test]
    fn reloaded_secret_derives_the_same_public_key() {
        let secret = generate_secret_z85();
        let public = public_from_secret_z85(&secret).unwrap();
        assert_eq!(secret.len(), 40);
        assert_eq!(public, public_from_secret_z85(&secret.clone()).unwrap());
        assert_ne!(public, secret);
        validate_public_z85(&public).unwrap();
        assert_ne!(secret, generate_secret_z85());
    }

    #[test]
    fn malformed_keys_are_rejected_without_echoing_them() {
        for bad in ["", "tooshort", "0123456789012345678901234567890123456789~"] {
            let secret = public_from_secret_z85(bad).unwrap_err().to_string();
            let public = validate_public_z85(bad).unwrap_err().to_string();
            if !bad.is_empty() {
                assert!(!secret.contains(bad), "the secret leaked: {secret}");
                assert!(!public.contains(bad), "the key leaked: {public}");
            }
        }
    }

    /// A REP server that admits only `allowed`, and a REQ client with `client_secret`.
    async fn exchange(server_secret: &str, allowed: &str, client_secret: &str) -> Option<String> {
        let url = next_url();
        let mut rep = ZeroMqOmqConsumer::new(&ZeroMqConfig {
            url: url.clone(),
            socket_type: Some(ZeroMqSocketType::Rep),
            bind: true,
            curve: Some(ZeroMqCurveConfig {
                secret_key: server_secret.to_string(),
                server_key: None,
                allowed_clients: vec![allowed.to_string()],
            }),
            ..Default::default()
        })
        .await
        .unwrap();
        let req = ZeroMqOmqPublisher::new(&ZeroMqConfig {
            url,
            socket_type: Some(ZeroMqSocketType::Req),
            curve: Some(ZeroMqCurveConfig {
                secret_key: client_secret.to_string(),
                server_key: Some(public_from_secret_z85(server_secret).unwrap()),
                allowed_clients: Vec::new(),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
        let responder = tokio::spawn(async move {
            let batch = rep.receive_batch(1).await.unwrap();
            (batch.commit)(vec![MessageDisposition::Reply(CanonicalMessage::from(
                "pong",
            ))])
            .await
            .unwrap();
        });
        let sent = tokio::time::timeout(
            Duration::from_millis(1500),
            req.send_batch(vec![CanonicalMessage::from("ping")]),
        )
        .await;
        responder.abort();
        match sent {
            Ok(Ok(SentBatch::Partial {
                responses: Some(responses),
                ..
            })) => responses.first().map(|r| r.get_payload_str().to_string()),
            _ => None,
        }
    }

    #[tokio::test]
    async fn provisioned_identities_authenticate_a_req_rep_exchange() {
        let server_secret = generate_secret_z85();
        let client_secret = generate_secret_z85();
        let client_public = public_from_secret_z85(&client_secret).unwrap();
        let reply = exchange(&server_secret, &client_public, &client_secret).await;
        assert_eq!(reply.as_deref(), Some("pong"));

        let outsider = generate_secret_z85();
        assert_eq!(
            exchange(&server_secret, &client_public, &outsider).await,
            None
        );
    }
}
