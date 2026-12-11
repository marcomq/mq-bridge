//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! How a publisher answers a `lookup`, shared by the middleware and the plugin host.

use crate::CanonicalMessage;
use crate::traits::{MessagePublisher, PublisherError, Sent};
use bytes::Bytes;
use futures::StreamExt;
use serde_json::Value;

const HTTP_STATUS_CODE: &str = "http_status_code";

tokio::task_local! {
    /// The asking lookup's `concurrency`, for a middleware on `from` that answers it.
    pub(crate) static CONCURRENCY: usize;
}

/// Answers every request, in order: one batched lookup when `from` supports it, else one
/// request per message, the lookup's `concurrency` at a time. `None` = not found.
pub(crate) async fn answer_all<T>(
    from: &dyn MessagePublisher,
    requests: Vec<CanonicalMessage>,
    read: fn(Sent) -> Result<Option<T>, PublisherError>,
    from_value: fn(Value) -> T,
) -> Vec<Result<Option<T>, PublisherError>> {
    let n = requests.len();
    if n == 0 {
        return Vec::new();
    }
    let short = |answered: usize| {
        let error = || anyhow::anyhow!("lookup: `from` answered {answered} of {n} requests");
        (0..n)
            .map(|_| Err(PublisherError::NonRetryable(error())))
            .collect()
    };
    match from.lookup_each(&requests).await {
        Some(found) if found.len() == n => {
            return found
                .into_iter()
                .map(|r| r.map(|o| o.map(from_value)))
                .collect();
        }
        Some(found) => return short(found.len()),
        None => {}
    }
    match from.lookup_batch(&requests).await {
        Some(Ok(found)) if found.len() == n => {
            found.into_iter().map(|o| Ok(o.map(from_value))).collect()
        }
        Some(Ok(found)) => short(found.len()),
        Some(Err(e)) => (0..n).map(|_| Err(duplicate(&e))).collect(),
        None => {
            let concurrency = CONCURRENCY.try_with(|c| *c).unwrap_or(1);
            futures::stream::iter(requests)
                .map(|r| async move { read(from.send(r).await?) })
                .buffered(concurrency)
                .collect()
                .await
        }
    }
}

/// Answers a lookup for a middleware on `from`, given what it made of each request:
/// rewritten, `None` when it dropped it, or its error. The rest go to `inner` together.
pub(crate) async fn lookup_through(
    inner: &dyn MessagePublisher,
    outcomes: Vec<Result<Option<CanonicalMessage>, PublisherError>>,
) -> Vec<Result<Option<Value>, PublisherError>> {
    let mut forwarded = Vec::with_capacity(outcomes.len());
    let slots: Vec<_> = outcomes
        .into_iter()
        .map(|outcome| match outcome {
            Ok(Some(request)) => {
                forwarded.push(request);
                None
            }
            Ok(None) => Some(Err(PublisherError::NonRetryable(Skipped.into()))),
            Err(e) => Some(Err(e)),
        })
        .collect();
    let mut answers = answer_all(inner, forwarded, answer_of, |v| v)
        .await
        .into_iter();
    slots
        .into_iter()
        .map(|slot| slot.unwrap_or_else(|| answers.next().expect("one answer per request")))
        .collect()
}

/// A middleware on a lookup's `from` dropped the request. The lookup leaves the message as it
/// was, as Redpanda Connect's `branch` does when `request_map` deletes the request.
#[derive(Debug)]
struct Skipped;

impl std::fmt::Display for Skipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("lookup: a middleware on `from` dropped the request")
    }
}

impl std::error::Error for Skipped {}

/// Whether the request for this answer was dropped on its way to `from`.
pub(crate) fn is_skipped<T>(answer: &Result<T, PublisherError>) -> bool {
    matches!(answer, Err(PublisherError::NonRetryable(e)) if e.is::<Skipped>())
}

/// What a lookup reads from one answer of `from`; `None` when it found nothing.
pub(crate) fn answer_of(sent: Sent) -> Result<Option<Value>, PublisherError> {
    let Some(payload) = answer_payload(sent)? else {
        return Ok(None);
    };
    let value = serde_json::from_slice(&payload)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&payload).into_owned()));
    Ok((!value.is_null()).then_some(value))
}

/// The payload of one answer of `from`; `None` when it found nothing.
pub(crate) fn answer_payload(sent: Sent) -> Result<Option<Bytes>, PublisherError> {
    let response = match sent {
        Sent::Response(response) => response,
        Sent::Ack => {
            return Err(PublisherError::NonRetryable(anyhow::anyhow!(
                "lookup: the `from` endpoint returned no response; it must be request-capable"
            )));
        }
    };
    if let Some(status) = response
        .get_metadata(HTTP_STATUS_CODE)
        .and_then(|s| s.parse::<u16>().ok())
    {
        match status {
            404 => return Ok(None),
            // 401 and 403 are a credential problem, not a fault of the message.
            401 | 403 | 408 | 429 | 500..=504 => {
                return Err(PublisherError::Retryable(anyhow::anyhow!(
                    "lookup: HTTP status {status}"
                )));
            }
            400.. => {
                return Err(PublisherError::NonRetryable(anyhow::anyhow!(
                    "lookup: HTTP status {status}"
                )));
            }
            _ => {}
        }
    }
    if response.payload.is_empty() {
        return Ok(None);
    }
    Ok(Some(response.payload))
}

/// A copy of a batch-wide error for each message it fails.
pub(crate) fn duplicate(e: &PublisherError) -> PublisherError {
    let copy = anyhow::anyhow!("{e:#}");
    match e {
        PublisherError::Retryable(_) => PublisherError::Retryable(copy),
        PublisherError::NonRetryable(_) => PublisherError::NonRetryable(copy),
        PublisherError::Connection(_) => PublisherError::Connection(copy),
    }
}
