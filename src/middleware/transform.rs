//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Declarative JSON reshaping: field mapping, then schema-directed coercion.
//!
//! Both stages run over a single `serde_json::Value` parsed once per message, so a
//! message is never round-tripped through bytes between stages. Everything derived from
//! configuration (source paths, the schema) is compiled once in `new()`.
//!
//! Building that `Value` is the dominant cost — a seven-field object costs about fifteen
//! allocations, most of them for fields the schema leaves exactly as they were. So when
//! the configuration allows it (`Strategy::Walk`), `transform_fast` walks the payload's
//! top-level fields as borrowed spans and copies the untouched ones straight to the
//! output, parsing only the fields that actually need work and handing those to the very
//! same `apply`. It decides *whether* a field is worth parsing, never *how* it is
//! transformed, so the two routes cannot drift apart in behaviour; `fast_path_equivalence`
//! holds them to that, including the two differences it documents.
//!
//! A projection — a mapping that lifts top-level fields to top-level output keys, with no
//! schema — gets the same treatment from `project_fast`: its output is a subset of the
//! input's fields, so the wanted spans are copied straight through and the dropped ones,
//! which are often the largest, are never parsed. Mappings outside that subset still parse
//! once into a `Value`, but pick values by moving them out rather than deep-cloning,
//! whenever no rule reads through another's path.
//!
//! Only the JSON Schema subset that matters for message integration is honoured:
//! `type`, `properties`, `required`, `default`, `items`, `nullable`, `enum`, plus
//! `contentMediaType`/`contentSchema` for embedded JSON. Other keywords are ignored
//! rather than rejected, so a fuller schema can be pointed at without being rewritten.
//!
//! [`path`] parses source paths and runs the mapping stage, and [`compiled`] ties the stages
//! together for one config. Types, value coercion and the compiled schema are in
//! [`crate::support::json_schema`].

#[cfg(all(feature = "file", feature = "arrow"))]
mod arrow;
mod compiled;
mod path;

use crate::CanonicalMessage;
use crate::models::TransformMiddleware;
use crate::support::json_schema::error::TransformError;
use crate::traits::{
    BoxFuture, ConsumerError, MessageConsumer, MessageDisposition, MessagePublisher,
    PublisherError, Received, ReceivedBatch, SentBatch,
};
use async_trait::async_trait;
use compiled::Compiled;
use std::any::Any;
use std::sync::Arc;

/// Metadata key carrying the failure description when `on_error: pass_through`.
pub const TRANSFORM_ERROR_KEY: &str = "mqb.transform_error";

#[cfg(test)]
mod tests;

/// Bench-only: applies the compiled configuration to every message and returns the total
/// output size. Lives here because `Compiled` is private to this module.
#[cfg(feature = "test-utils")]
#[doc(hidden)]
pub(crate) fn bench_apply(
    config: &TransformMiddleware,
    messages: &[CanonicalMessage],
) -> anyhow::Result<usize> {
    let compiled = Compiled::new(config)?;
    let mut total = 0;
    for message in messages {
        let mut message = message.clone();
        compiled
            .transform(&mut message)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        total += message.payload.len();
    }
    Ok(total)
}

/// One message's outcome: transformed (possibly annotated by the failure policy), or
/// rejected with the error that rejected it.
///
/// Boxed on the rejected side so the whole batch's `Vec` is sized by a transformed
/// message rather than by the far larger error pair.
type Transformed = Result<CanonicalMessage, Box<(CanonicalMessage, TransformError)>>;

fn apply_one(compiled: &Compiled, mut message: CanonicalMessage) -> Transformed {
    match compiled.transform(&mut message) {
        Ok(()) => Ok(message),
        Err(error) => match compiled.handle_failure(&mut message, error) {
            Ok(()) => Ok(message),
            Err(error) => Err(Box::new((message, error))),
        },
    }
}

/// Transforms a whole batch, spreading the work over cores when it is big enough.
/// Outcomes come back in input order.
async fn apply_batch(compiled: &Arc<Compiled>, messages: Vec<CanonicalMessage>) -> Vec<Transformed> {
    let compiled = Arc::clone(compiled);
    crate::support::parallel::map_messages(messages, move |message| apply_one(&compiled, message))
        .await
}

// --- Publisher attach point ---

pub struct TransformPublisher {
    inner: Box<dyn MessagePublisher>,
    compiled: Arc<Compiled>,
    /// Set by `accepts_packed`: CSV blocks go out as Arrow blocks.
    #[cfg(all(feature = "file", feature = "arrow"))]
    arrow: std::sync::atomic::AtomicBool,
}

impl TransformPublisher {
    pub fn new(
        inner: Box<dyn MessagePublisher>,
        config: &TransformMiddleware,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            inner,
            compiled: Arc::new(Compiled::new(config)?),
            #[cfg(all(feature = "file", feature = "arrow"))]
            arrow: Default::default(),
        })
    }

    /// Turns each `text/csv` block into an Arrow or NDJSON block, or into its transformed rows
    /// (with the block's `message_id`) when a record needs the row path. Blocks run in parallel.
    #[cfg(feature = "file")]
    async fn apply_to_blocks(&self, messages: Vec<CanonicalMessage>) -> Vec<Transformed> {
        use crate::support::pack::{NDJSON, PACK_COUNT_KEY, PACK_FORMAT_KEY};
        let compiled = Arc::clone(&self.compiled);
        let chunks = messages.len();
        #[cfg(feature = "arrow")]
        let arrow = self.arrow.load(std::sync::atomic::Ordering::Relaxed);
        let parts = crate::support::parallel::map_messages_in(messages, chunks, move |block| {
            let Some((header, spans)) = crate::codec::csv::csv_block_parts(&block) else {
                return vec![apply_one(&compiled, block)];
            };
            #[cfg(feature = "arrow")]
            if arrow {
                return arrow::transform_block(&compiled, &header, &block, &spans);
            }
            if let Some(body) = compiled.transform_csv(&header, &block.payload, &spans) {
                crate::support::probe::probe!("transform.csv_block.typed");
                let mut out = CanonicalMessage::new(body, Some(block.message_id));
                out.set_metadata(PACK_COUNT_KEY, spans.len().to_string());
                out.set_metadata(PACK_FORMAT_KEY, NDJSON);
                return vec![Ok(out)];
            }
            crate::support::probe::probe!("transform.csv_block.rows");
            (spans.iter())
                .filter_map(|&(start, end, _)| {
                    let mut row =
                        crate::codec::csv::decode_csv_row(&header, &block.payload[start..end])?;
                    row.message_id = block.message_id;
                    Some(apply_one(&compiled, row))
                })
                .collect()
        })
        .await;
        parts.into_iter().flatten().collect()
    }
}

#[async_trait]
impl MessagePublisher for TransformPublisher {
    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        if self.compiled.is_noop() {
            return self.inner.send_batch(messages).await;
        }
        // A row the sink failed comes back from a retry as the Arrow block this sent.
        #[cfg(all(feature = "file", feature = "arrow"))]
        if self.arrow.load(std::sync::atomic::Ordering::Relaxed)
            && (messages.iter())
                .all(|m| crate::support::pack::is_block(m, crate::support::pack::ARROW_STREAM))
        {
            return self.inner.send_batch(messages).await;
        }

        // Split across cores: an ordered sink serializes this whole call, so route
        // concurrency cannot overlap it and the batch itself is what has to parallelise.
        #[cfg(feature = "file")]
        let outcomes = match (messages.iter())
            .any(|m| crate::support::pack::is_block(m, crate::support::pack::CSV))
        {
            true => self.apply_to_blocks(messages).await,
            false => apply_batch(&self.compiled, messages).await,
        };
        #[cfg(not(feature = "file"))]
        let outcomes = apply_batch(&self.compiled, messages).await;

        let mut forwarded = Vec::with_capacity(outcomes.len());
        let mut failed: Vec<(CanonicalMessage, PublisherError)> = Vec::new();
        for outcome in outcomes {
            match outcome {
                Ok(message) => forwarded.push(message),
                Err(rejected) => {
                    let (message, error) = *rejected;
                    failed.push((message, error.into()));
                }
            }
        }

        if failed.is_empty() {
            return self.inner.send_batch(forwarded).await;
        }

        let mut responses = None;
        if !forwarded.is_empty() {
            // A transport-level error covers the whole batch, so it takes precedence:
            // the route retries it, and the rejected messages come back through here.
            match self.inner.send_batch(forwarded).await? {
                SentBatch::Ack => {}
                SentBatch::Partial {
                    responses: inner_responses,
                    failed: inner_failed,
                } => {
                    responses = inner_responses;
                    failed.extend(inner_failed);
                }
            }
        }

        Ok(SentBatch::Partial { responses, failed })
    }

    async fn lookup_each(
        &self,
        requests: &[CanonicalMessage],
    ) -> Option<Vec<Result<Option<serde_json::Value>, PublisherError>>> {
        let outcomes = if self.compiled.is_noop() {
            requests.iter().cloned().map(|r| Ok(Some(r))).collect()
        } else {
            apply_batch(&self.compiled, requests.to_vec())
                .await
                .into_iter()
                .map(|outcome| outcome.map(Some).map_err(|rejected| rejected.1.into()))
                .collect()
        };
        Some(crate::support::lookup_answer::lookup_through(self.inner.as_ref(), outcomes).await)
    }

    crate::traits::forward_publisher_meta!(inner);

    fn takes_publish_turn(&self) -> bool {
        self.inner.takes_publish_turn()
    }

    /// A schema-only transform writes `text/csv` blocks as Arrow blocks, or else as NDJSON
    /// blocks, for a sink that takes those.
    fn accepts_packed(&self, format: &str) -> crate::traits::PackSupport {
        use crate::traits::PackSupport::{Disabled, Unsupported};
        if !cfg!(feature = "file") || format != crate::support::pack::CSV {
            return Unsupported("transform turns text/csv blocks only".into());
        }
        #[cfg(all(feature = "file", feature = "arrow"))]
        {
            let arrow = arrow::writes_arrow(&self.compiled)
                && (self.inner)
                    .accepts_packed(crate::support::pack::ARROW_STREAM)
                    .is_accept();
            self.arrow.store(arrow, std::sync::atomic::Ordering::Relaxed);
            if arrow {
                return crate::traits::PackSupport::Accept;
            }
        }
        let inner = self.inner.accepts_packed(crate::support::pack::NDJSON);
        if !self.compiled.is_schema_only() {
            return Disabled("transform does more than apply a schema".into()).and(inner);
        }
        inner
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

// --- Consumer attach point ---

pub struct TransformConsumer {
    inner: Box<dyn MessageConsumer>,
    compiled: Arc<Compiled>,
}

impl TransformConsumer {
    pub fn new(
        inner: Box<dyn MessageConsumer>,
        config: &TransformMiddleware,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            inner,
            compiled: Arc::new(Compiled::new(config)?),
        })
    }
}

#[async_trait]
impl MessageConsumer for TransformConsumer {
    fn set_exit_on_empty(&mut self, exit_on_empty: bool) {
        self.inner.set_exit_on_empty(exit_on_empty);
    }

    fn commit_requires_order(&self) -> bool {
        self.inner.commit_requires_order()
    }

    fn on_connect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        self.inner.on_connect_hook()
    }

    fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        self.inner.on_disconnect_hook()
    }

    async fn receive(&mut self) -> Result<Received, ConsumerError> {
        loop {
            let received = self.inner.receive().await?;
            if self.compiled.is_noop() {
                return Ok(received);
            }
            let Received {
                mut message,
                commit,
            } = received;
            let outcome = self
                .compiled
                .transform(&mut message)
                .or_else(|error| self.compiled.handle_failure(&mut message, error));
            match outcome {
                Ok(()) => return Ok(Received { message, commit }),
                Err(error) => {
                    tracing::error!(
                        message_id = format_args!("{:032x}", message.message_id),
                        "Rejecting invalid input message: {error}"
                    );
                    // Ack the rejected message so it is not redelivered forever, then wait
                    // for the next one. A data problem must not surface as a consumer
                    // error, which the route would treat as a reason to reconnect.
                    commit(MessageDisposition::Ack)
                        .await
                        .map_err(ConsumerError::Connection)?;
                }
            }
        }
    }

    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        loop {
            let batch = self.inner.receive_batch(max_messages).await?;
            if self.compiled.is_noop() {
                return Ok(batch);
            }

            let ReceivedBatch { messages, commit } = batch;
            let original_len = messages.len();
            let outcomes = apply_batch(&self.compiled, messages).await;
            let mut kept = Vec::with_capacity(original_len);
            let mut kept_indices: Vec<usize> = Vec::with_capacity(original_len);

            for (index, outcome) in outcomes.into_iter().enumerate() {
                match outcome {
                    Ok(message) => {
                        kept_indices.push(index);
                        kept.push(message);
                    }
                    Err(rejected) => {
                        let (message, error) = *rejected;
                        tracing::error!(
                            message_id = format_args!("{:032x}", message.message_id),
                            "Rejecting invalid input message: {error}"
                        );
                    }
                }
            }

            if kept.len() == original_len {
                return Ok(ReceivedBatch {
                    messages: kept,
                    commit,
                });
            }

            if kept.is_empty() {
                // Every message in a non-empty batch was rejected. Ack them so they are not
                // redelivered forever, then loop to fetch the next batch rather than surfacing
                // an empty (idle-looking) one — mirroring the `receive()` path above.
                if original_len > 0 {
                    commit(vec![MessageDisposition::Ack; original_len])
                        .await
                        .map_err(ConsumerError::Connection)?;
                }
                continue;
            }

            // Partial retention: rejected slots are acked and the caller's dispositions are
            // placed back at the indices they actually came from, which keeps at-least-once
            // intact for the surviving messages.
            let remapped = Box::new(move |dispositions: Vec<MessageDisposition>| {
                let mut full = vec![MessageDisposition::Ack; original_len];
                for (slot, disposition) in kept_indices.into_iter().zip(dispositions) {
                    full[slot] = disposition;
                }
                commit(full)
            });

            return Ok(ReceivedBatch {
                messages: kept,
                commit: remapped,
            });
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
