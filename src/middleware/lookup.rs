//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Enriches each message with the responses of other, request-capable endpoints.

use crate::CanonicalMessage;
use crate::command_handler::same_kind;
use crate::endpoints::create_publisher_from_route;
use crate::errors::InvalidConfig;
use crate::middleware::raw_json::write_at;
use crate::models::{Endpoint, LookupMiddleware};
use crate::support::interpolation::{CompiledTemplate, has_dot_segment};
use crate::support::lookup_answer::{CONCURRENCY, answer_all, answer_payload, is_skipped};
use crate::traits::{
    BatchCommitFunc, ConsumerError, EndpointStatus, MessageConsumer, MessageDisposition,
    MessagePublisher, PublisherError, ReceivedBatch, Sent, SentBatch,
};
use async_trait::async_trait;
use bytes::Bytes;
use serde_json::{Value, value::RawValue};
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const FOUND: &str = "lookup.found";

struct Entry {
    from: Arc<dyn MessagePublisher>,
    metadata: Vec<(String, CompiledTemplate)>,
    payload: Option<CompiledTemplate>,
    into: Vec<String>,
    found_key: String,
}

/// JSON-escapes values when the request is JSON: by its `content-type`, else by its first character.
fn payload_template(
    template: &str,
    metadata: &HashMap<String, String>,
) -> anyhow::Result<CompiledTemplate> {
    let content_type = metadata
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str())
        .or_else(|| {
            template
                .trim_start()
                .starts_with(['{', '['])
                .then_some("application/json")
        });
    CompiledTemplate::compile(template, content_type)
}

/// Percent-encodes values in `http_path` and `http_query`, which a `http` sink builds its URL from.
pub(crate) fn metadata_template(key: &str, template: &str) -> anyhow::Result<CompiledTemplate> {
    let compiled = match key {
        "http_path" | "http_query" => CompiledTemplate::compile_url(template)?,
        _ => CompiledTemplate::compile(template, None)?,
    };
    // `check_metadata` would refuse every message.
    if key == "http_path" && compiled.has_escaped_values() && compiled.has_fixed_dot_segment() {
        anyhow::bail!("`http_path` must not have a `.` or `..` segment: '{template}'");
    }
    Ok(compiled)
}

/// Refuses an `http_path` in which a value such as `..` would lead to another path.
pub(crate) fn check_metadata(
    key: &str,
    template: &CompiledTemplate,
    value: &str,
) -> Result<(), PublisherError> {
    if key == "http_path" && has_dot_segment(value) && template.has_escaped_values() {
        return Err(PublisherError::NonRetryable(anyhow::anyhow!(
            "a value would give `http_path` a `.` or `..` segment, which can lead to another path"
        )));
    }
    Ok(())
}

impl Entry {
    async fn new(
        from: &Endpoint,
        metadata: &HashMap<String, String>,
        payload: Option<&str>,
        into: &str,
        route_name: &str,
    ) -> anyhow::Result<Self> {
        let path = into.trim().trim_start_matches('$').trim_start_matches('.');
        if into.trim().is_empty() {
            anyhow::bail!("lookup: `into` is empty; use `$` to replace the whole payload");
        }
        let into: Vec<String> = if path.is_empty() {
            if into.trim() != "$" {
                anyhow::bail!(
                    "lookup: invalid `into` path '{into}'; use `$` to replace the whole payload"
                );
            }
            Vec::new()
        } else {
            path.split('.').map(str::to_string).collect()
        };
        if into.iter().any(String::is_empty) {
            anyhow::bail!("lookup: invalid `into` path '{}'", into.join("."));
        }
        let payload = (payload.map(|t| payload_template(t, metadata)))
            .transpose()
            .map_err(InvalidConfig)?;
        let metadata = metadata
            .iter()
            .map(|(k, t)| Ok((k.clone(), metadata_template(k, t)?)))
            .collect::<anyhow::Result<_>>()
            .map_err(InvalidConfig)?;
        if from
            .middlewares
            .iter()
            .any(|m| matches!(m, crate::models::Middleware::Parallel(_)))
        {
            return Err(InvalidConfig(anyhow::anyhow!(
                "lookup: `parallel` cannot be set on a lookup's `from`; set it on the route's input or output"
            ))
            .into());
        }
        // Box::pin breaks the recursive async type, as in the dlq middleware.
        let from = Box::pin(create_publisher_from_route(route_name, &with_status(from))).await?;
        let found_key = if into.is_empty() {
            FOUND.to_string()
        } else {
            format!("lookup.{}.found", into.join("."))
        };
        Ok(Self {
            from,
            metadata,
            payload,
            into,
            found_key,
        })
    }

    /// `into: $`: the response becomes the whole payload.
    fn replaces(&self) -> bool {
        self.into.is_empty()
    }

    /// The request `from` answers for this message.
    fn request(&self, msg: &CanonicalMessage) -> Result<CanonicalMessage, PublisherError> {
        let mut request = match &self.payload {
            Some(t) => CanonicalMessage::new(t.render(Some(msg)), None),
            None => {
                let mut request = msg.clone();
                // An incoming message must not steer an `http` lookup; only `metadata` may.
                for key in ["http_method", "http_path", "http_query"] {
                    request.remove_metadata(key);
                }
                request
            }
        };
        for (key, template) in &self.metadata {
            let value = String::from_utf8_lossy(&template.render(Some(msg))).into_owned();
            check_metadata(key, template, &value)?;
            request.set_metadata(key, value);
        }
        Ok(request)
    }

    /// Answers every message, in order, as JSON bytes. `None` = not found.
    async fn fetch_json(
        &self,
        msgs: &[&CanonicalMessage],
        concurrency: usize,
    ) -> Vec<Result<Option<Bytes>, PublisherError>> {
        let mut requests = Vec::with_capacity(msgs.len());
        let mut refused = Vec::new();
        for (at, msg) in msgs.iter().enumerate() {
            match self.request(msg) {
                Ok(request) => requests.push(request),
                Err(e) => refused.push((at, e)),
            }
        }
        let answers = CONCURRENCY
            .scope(
                concurrency,
                answer_all(self.from.as_ref(), requests, json_of, json_bytes),
            )
            .await;
        if refused.is_empty() {
            return answers;
        }
        let mut answers = answers.into_iter();
        let mut refused = refused.into_iter().peekable();
        (0..msgs.len())
            .map(|at| match refused.next_if(|(i, _)| *i == at) {
                Some((_, e)) => Err(e),
                None => answers.next().expect("one answer per request"),
            })
            .collect()
    }
}

/// As `answer_of`, as JSON bytes: a valid JSON answer is passed on unparsed.
fn json_of(sent: Sent) -> Result<Option<Bytes>, PublisherError> {
    let Some(payload) = answer_payload(sent)? else {
        return Ok(None);
    };
    match serde_json::from_slice::<&RawValue>(&payload) {
        Ok(raw) if raw.get() == "null" => Ok(None),
        Ok(_) => Ok(Some(payload)),
        Err(_) => Ok(Some(json_bytes(Value::String(
            String::from_utf8_lossy(&payload).into_owned(),
        )))),
    }
}

fn json_bytes(value: Value) -> Bytes {
    serde_json::to_vec(&value)
        .expect("a JSON value serializes")
        .into()
}

/// An `http` source hands its status to the lookup, which decides: 404 is "not found",
/// 401 and 403 are retried. Its own classification would drop those messages.
fn with_status(from: &crate::models::Endpoint) -> crate::models::Endpoint {
    let mut from = from.clone();
    if let crate::models::EndpointType::Http(http) = &mut from.endpoint_type {
        http.pass_through_status = true;
    }
    from
}

/// The entries of one `lookup` middleware, shared by its publisher and consumer side.
struct Lookup {
    entries: Vec<Entry>,
    concurrency: usize,
}

impl Lookup {
    async fn new(config: &LookupMiddleware, route_name: &str) -> anyhow::Result<Self> {
        let mut entries = Vec::with_capacity(config.entries.len() + 1);
        match (&config.from, &config.into) {
            (Some(from), Some(into)) => {
                let payload = config.payload.as_deref();
                entries.push(Entry::new(from, &config.metadata, payload, into, route_name).await?);
            }
            (None, None) if config.metadata.is_empty() && config.payload.is_none() => {}
            _ => {
                return Err(InvalidConfig(anyhow::anyhow!(
                    "lookup: `from` and `into` must be set together"
                ))
                .into());
            }
        }
        for e in &config.entries {
            let payload = e.payload.as_deref();
            entries.push(Entry::new(&e.from, &e.metadata, payload, &e.into, route_name).await?);
        }
        if entries.is_empty() {
            return Err(InvalidConfig(anyhow::anyhow!(
                "lookup: set `from` and `into`, or list `entries`"
            ))
            .into());
        }
        if entries.len() > 1 && entries.iter().any(Entry::replaces) {
            return Err(InvalidConfig(anyhow::anyhow!(
                "lookup: `into: $` replaces the whole payload, so it must be the only lookup; use a second `lookup` middleware for the others"
            ))
            .into());
        }
        Ok(Self {
            entries,
            concurrency: config.concurrency.max(1),
        })
    }

    async fn enrich(
        &self,
        msg: CanonicalMessage,
    ) -> Result<CanonicalMessage, (CanonicalMessage, PublisherError)> {
        self.enrich_batch(vec![msg])
            .await
            .pop()
            .expect("one result per message")
    }

    /// Runs every entry once for the whole batch, in parallel, and writes their results.
    async fn enrich_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Vec<Result<CanonicalMessage, (CanonicalMessage, PublisherError)>> {
        if let [entry] = self.entries.as_slice() {
            if entry.replaces() {
                let targets: Vec<&CanonicalMessage> = messages.iter().collect();
                let answers = entry.fetch_json(&targets, self.concurrency).await;
                return messages.into_iter().zip(answers).map(replace).collect();
            }
        }
        let docs: Vec<Result<(), PublisherError>> = messages
            .iter()
            .map(|m| {
                let checked = serde_json::from_slice::<serde::de::IgnoredAny>(&m.payload);
                checked.map(drop).map_err(|e| {
                    PublisherError::NonRetryable(anyhow::anyhow!(
                        "lookup: payload is not JSON: {e}"
                    ))
                })
            })
            .collect();
        let targets: Vec<&CanonicalMessage> = messages
            .iter()
            .zip(&docs)
            .filter(|(_, d)| d.is_ok())
            .map(|(m, _)| m)
            .collect();
        let fetches = self
            .entries
            .iter()
            .map(|entry| entry.fetch_json(&targets, self.concurrency));
        let mut per_entry: Vec<_> = futures::future::join_all(fetches)
            .await
            .into_iter()
            .map(Vec::into_iter)
            .collect();
        messages
            .into_iter()
            .zip(docs)
            .map(|(msg, doc)| {
                if let Err(e) = doc {
                    return Err((msg, e));
                }
                let results = per_entry
                    .iter_mut()
                    .map(|r| r.next().expect("one result per message"));
                self.apply(msg, results)
            })
            .collect()
    }

    /// Writes each entry's result into the message, or fails it on the first entry error. An
    /// entry whose request was dropped on its way to `from` leaves its field and flag alone.
    fn apply(
        &self,
        mut msg: CanonicalMessage,
        results: impl Iterator<Item = Result<Option<Bytes>, PublisherError>>,
    ) -> Result<CanonicalMessage, (CanonicalMessage, PublisherError)> {
        // Drain every entry first, so the per-entry iterators stay aligned across messages.
        let results = match self
            .entries
            .iter()
            .zip(results)
            .filter(|(_, result)| !is_skipped(result))
            .map(|(entry, result)| result.map(|found| (entry, found)))
            .collect::<Vec<_>>()
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(results) if results.is_empty() => return Ok(msg),
            Ok(results) => results,
            Err(e) => return Err((msg, e)),
        };
        // A skipped entry found nothing either.
        let mut all_found = results.len() == self.entries.len();
        let mut values = Vec::with_capacity(results.len());
        for (entry, found) in results {
            let has_record = holds_record(found.as_deref());
            all_found &= has_record;
            msg.set_metadata(&entry.found_key, has_record.to_string());
            let json = found.map_or_else(|| b"null".to_vec(), |found| found.to_vec());
            values.push((entry.into.as_slice(), json));
        }
        msg.set_metadata(FOUND, all_found.to_string());
        match write_at(&msg.payload, values, "lookup") {
            Ok(bytes) => {
                msg.payload = bytes.into();
                Ok(msg)
            }
            Err(e) => Err((msg, PublisherError::NonRetryable(e))),
        }
    }
}

/// Whether a JSON answer holds a record: an empty array is written, but found nothing.
fn holds_record(answer: Option<&[u8]>) -> bool {
    answer.is_some_and(|json| {
        let mut bytes = json.iter().filter(|b| !b.is_ascii_whitespace());
        bytes.next() != Some(&b'[') || bytes.next() != Some(&b']')
    })
}

/// `into: $`: the answer becomes the payload as is, or `null` when nothing was found.
fn replace(
    (mut msg, answer): (CanonicalMessage, Result<Option<Bytes>, PublisherError>),
) -> Result<CanonicalMessage, (CanonicalMessage, PublisherError)> {
    let found = match answer {
        Ok(found) => found,
        Err(_) if is_skipped(&answer) => return Ok(msg),
        Err(e) => return Err((msg, e)),
    };
    msg.set_metadata(FOUND, holds_record(found.as_deref()).to_string());
    msg.payload = found.unwrap_or_else(|| Bytes::from_static(b"null"));
    Ok(msg)
}

pub struct LookupPublisher {
    inner: Box<dyn MessagePublisher>,
    lookup: Lookup,
}

impl LookupPublisher {
    pub async fn new(
        inner: Box<dyn MessagePublisher>,
        config: &LookupMiddleware,
        route_name: &str,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            inner,
            lookup: Lookup::new(config, route_name).await?,
        })
    }
}

#[async_trait]
impl MessagePublisher for LookupPublisher {
    async fn send(&self, message: CanonicalMessage) -> Result<Sent, PublisherError> {
        let message = self.lookup.enrich(message).await.map_err(|(_, e)| e)?;
        self.inner.send(message).await
    }

    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let arrived: Vec<Bytes> = messages.iter().map(|m| m.payload.clone()).collect();
        let results = self.lookup.enrich_batch(messages).await;
        let mut enriched = Vec::with_capacity(results.len());
        let mut originals = Vec::with_capacity(results.len());
        let mut failed = Vec::new();
        let mut shared = HashSet::new();
        for (result, original) in results.into_iter().zip(arrived) {
            match result {
                Ok(mut m) => {
                    // `into: $` can give several messages one buffer. Those with the same id
                    // get their own, by which `restore_payloads` tells them apart.
                    if !m.payload.is_unique() && !shared.insert(m.message_id) {
                        m.payload = Bytes::copy_from_slice(&m.payload);
                    }
                    originals.push((m.message_id, original, m.payload.clone()));
                    enriched.push(m);
                }
                Err(f) => failed.push(f),
            }
        }
        if enriched.is_empty() && !failed.is_empty() {
            return Ok(SentBatch::from_failures(failed));
        }
        // Kept only next to a refused message, which must not take the error of the others.
        let submitted = match failed.is_empty() {
            true => Vec::new(),
            false => enriched.clone(),
        };
        match self.inner.send_batch(enriched).await {
            Err(e) if failed.is_empty() => Err(e),
            Err(e) => {
                let unsent = submitted.into_iter().zip(originals);
                failed.extend(unsent.map(|(mut message, (_, original, _))| {
                    message.payload = original;
                    (message, same_kind(&e))
                }));
                Ok(SentBatch::from_failures(failed))
            }
            Ok(SentBatch::Ack) => Ok(SentBatch::from_failures(failed)),
            Ok(SentBatch::Partial {
                responses,
                failed: mut unsent,
            }) => {
                // A `retry` must look up the original, not the previous answer.
                super::restore_payloads(originals, &mut unsent);
                unsent.extend(failed);
                Ok(SentBatch::Partial {
                    responses,
                    failed: unsent,
                })
            }
        }
    }

    crate::traits::forward_publisher_meta!(inner);

    fn takes_publish_turn(&self) -> bool {
        self.inner.takes_publish_turn()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Enriches each received batch before the handler sees it. A retryable failure nacks the
/// whole batch and reconnects; a non-retryable one acks and drops only its message.
pub struct LookupConsumer {
    inner: Box<dyn MessageConsumer>,
    lookup: Lookup,
}

impl LookupConsumer {
    pub async fn new(
        inner: Box<dyn MessageConsumer>,
        config: &LookupMiddleware,
        route_name: &str,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            inner,
            lookup: Lookup::new(config, route_name).await?,
        })
    }
}

#[async_trait]
impl MessageConsumer for LookupConsumer {
    crate::traits::forward_consumer_meta!(inner);

    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        loop {
            let ReceivedBatch { messages, commit } = self.inner.receive_batch(max_messages).await?;
            if messages.is_empty() {
                return Ok(ReceivedBatch { messages, commit });
            }
            let len = messages.len();
            let mut enriched = Vec::with_capacity(len);
            let mut kept = Vec::with_capacity(len);
            let mut dropped = Vec::new();
            let mut transient = None;
            for (i, result) in self
                .lookup
                .enrich_batch(messages)
                .await
                .into_iter()
                .enumerate()
            {
                match result {
                    Ok(m) => {
                        enriched.push(m);
                        kept.push(i);
                    }
                    Err((m, PublisherError::NonRetryable(e))) => dropped.push((m.message_id, e)),
                    Err((_, PublisherError::Retryable(e) | PublisherError::Connection(e))) => {
                        transient = Some(e);
                        break;
                    }
                }
            }
            if let Some(e) = transient {
                if let Err(nack) = commit(vec![MessageDisposition::Nack; len]).await {
                    tracing::warn!("lookup: failed to nack the batch: {nack}");
                }
                return Err(ConsumerError::Connection(e));
            }
            for (id, e) in dropped {
                tracing::error!(
                    message_id = format_args!("{id:032x}"),
                    "lookup: dropping input message: {e:#}"
                );
            }
            if enriched.is_empty() {
                commit(vec![MessageDisposition::Ack; len])
                    .await
                    .map_err(ConsumerError::Connection)?;
                continue;
            }
            if kept.len() == len {
                return Ok(ReceivedBatch {
                    messages: enriched,
                    commit,
                });
            }
            // Dropped messages are acked; the kept ones take the route's dispositions.
            let commit: BatchCommitFunc = Box::new(move |dispositions| {
                let mut all = vec![MessageDisposition::Ack; len];
                for (i, d) in kept.into_iter().zip(dispositions) {
                    all[i] = d;
                }
                commit(all)
            });
            return Ok(ReceivedBatch {
                messages: enriched,
                commit,
            });
        }
    }

    async fn status(&self) -> EndpointStatus {
        self.inner.status().await
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoints::memory::MemoryPublisher;
    use serde_json::json;

    #[test]
    fn an_http_source_hands_its_status_to_the_lookup() {
        let from: crate::models::Endpoint =
            serde_json::from_value(json!({"http": {"url": "http://localhost:1"}})).unwrap();
        let crate::models::EndpointType::Http(http) = with_status(&from).endpoint_type else {
            panic!("still an http endpoint");
        };
        assert!(http.pass_through_status);
    }

    async fn lookup(
        sink_name: &str,
        config_yaml: &str,
    ) -> (LookupPublisher, crate::endpoints::memory::MemoryChannel) {
        let sink = MemoryPublisher::new_local(sink_name, 16);
        let channel = sink.channel();
        let config: LookupMiddleware = serde_yaml_ng::from_str(config_yaml).unwrap();
        let publisher = LookupPublisher::new(Box::new(sink), &config, "lookup_test")
            .await
            .unwrap();
        (publisher, channel)
    }

    #[tokio::test]
    async fn parallel_on_the_from_endpoint_is_refused() {
        let config: LookupMiddleware = serde_yaml_ng::from_str(
            "from: { static: { body: '{}', raw: true }, middlewares: [ { parallel: {} } ] }\ninto: x",
        )
        .unwrap();
        let sink = MemoryPublisher::new_local("lookup_from_parallel", 1);
        let err = LookupPublisher::new(Box::new(sink), &config, "lookup_test")
            .await
            .err()
            .expect("refused");
        assert!(err.to_string().contains("lookup's `from`"), "{err}");
    }

    fn msg(value: Value) -> CanonicalMessage {
        CanonicalMessage::from_json(value).unwrap()
    }

    fn payload(m: &CanonicalMessage) -> Value {
        serde_json::from_slice(&m.payload).unwrap()
    }

    #[tokio::test]
    async fn writes_the_response_at_the_into_path() {
        let (publisher, channel) = lookup(
            "lookup_into",
            r#"
from: { static: { body: '{"name":"user-${payload:id}"}', raw: true } }
into: customer.profile
"#,
        )
        .await;
        let result = publisher
            .send_batch(vec![msg(json!({"id": 1})), msg(json!({"id": 2}))])
            .await
            .unwrap();
        assert!(matches!(result, SentBatch::Ack));
        let sent = channel.drain_messages();
        assert_eq!(
            payload(&sent[0]),
            json!({"id": 1, "customer": {"profile": {"name": "user-1"}}})
        );
        assert_eq!(payload(&sent[1])["customer"]["profile"]["name"], "user-2");
        assert_eq!(sent[1].get_metadata(FOUND), Some("true"));
    }

    #[tokio::test]
    async fn an_empty_or_404_response_writes_null() {
        for from in [
            r#"{ static: { body: "", raw: true } }"#,
            r#"{ static: { body: '{"a":1}', raw: true, metadata: { http_status_code: "404" } } }"#,
        ] {
            let (publisher, channel) =
                lookup("lookup_null", &format!("from: {from}\ninto: user")).await;
            publisher.send(msg(json!({"id": 1}))).await.unwrap();
            let sent = channel.drain_messages();
            assert_eq!(payload(&sent[0]), json!({"id": 1, "user": null}), "{from}");
            assert_eq!(sent[0].get_metadata(FOUND), Some("false"));
        }
    }

    #[tokio::test]
    async fn an_array_is_written_as_is_and_an_empty_one_is_not_found() {
        for (body, found) in [
            (r#"[{"n":1},{"n":2}]"#, "true"),
            ("[[]]", "true"),
            ("[]", "false"),
            (" [ ] ", "false"),
        ] {
            let array: Value = serde_json::from_str(body).unwrap();
            for (into, expected) in [
                ("orders", json!({"id": 1, "orders": array})),
                ("$", array.clone()),
            ] {
                let (publisher, channel) = lookup(
                    "lookup_array",
                    &format!("from: {{ static: {{ body: '{body}', raw: true }} }}\ninto: {into}"),
                )
                .await;
                publisher.send(msg(json!({"id": 1}))).await.unwrap();
                let sent = channel.drain_messages();
                assert_eq!(payload(&sent[0]), expected);
                assert_eq!(sent[0].get_metadata(FOUND), Some(found), "{body} {into}");
            }
        }
    }

    #[tokio::test]
    async fn an_endpoint_without_a_response_fails_the_message() {
        let (publisher, channel) =
            lookup("lookup_no_response", "from: { null: null }\ninto: user").await;
        let result = publisher
            .send_batch(vec![msg(json!({"id": 1}))])
            .await
            .unwrap();
        let SentBatch::Partial { failed, .. } = result else {
            panic!("expected a partial failure");
        };
        assert_eq!(failed.len(), 1);
        assert!(matches!(failed[0].1, PublisherError::NonRetryable(_)));
        assert_eq!(payload(&failed[0].0), json!({"id": 1}));
        assert!(channel.drain_messages().is_empty());
    }

    #[tokio::test]
    async fn entries_run_in_parallel_with_a_found_flag_each() {
        let (publisher, channel) = lookup(
            "lookup_entries",
            r#"
from: { static: { body: '{"n":1}', raw: true }, middlewares: [ { delay: { delay_ms: 300 } } ] }
into: user
entries:
  - from: { static: { body: "", raw: true }, middlewares: [ { delay: { delay_ms: 300 } } ] }
    into: features.device
"#,
        )
        .await;
        let started = std::time::Instant::now();
        publisher.send(msg(json!({"id": 1}))).await.unwrap();
        assert!(started.elapsed() < std::time::Duration::from_millis(550));
        let sent = channel.drain_messages();
        assert_eq!(
            payload(&sent[0]),
            json!({"id": 1, "user": {"n": 1}, "features": {"device": null}})
        );
        let meta = |k: &str| sent[0].get_metadata(k);
        assert_eq!(meta("lookup.user.found"), Some("true"));
        assert_eq!(meta("lookup.features.device.found"), Some("false"));
        assert_eq!(meta(FOUND), Some("false"));
    }

    #[tokio::test]
    async fn from_and_into_must_be_set_together() {
        let config: LookupMiddleware = serde_yaml_ng::from_str("into: user").unwrap();
        let sink = MemoryPublisher::new_local("lookup_half", 16);
        let err = LookupPublisher::new(Box::new(sink), &config, "lookup_test")
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("together"), "{err}");
    }

    #[tokio::test]
    async fn into_root_replaces_the_payload_and_keeps_the_message() {
        let (publisher, channel) = lookup(
            "lookup_replace",
            r#"
from: { static: { body: '{"for":"${metadata:tenant}"}', raw: true } }
into: $
"#,
        )
        .await;
        let mut incoming = CanonicalMessage::new(b"not json".to_vec(), None);
        incoming.set_metadata("tenant", "acme");
        let id = incoming.message_id;
        publisher.send(incoming).await.unwrap();
        let sent = channel.drain_messages();
        assert_eq!(payload(&sent[0]), json!({"for": "acme"}));
        assert_eq!(sent[0].message_id, id);
        let meta = |k: &str| sent[0].get_metadata(k);
        assert_eq!(meta("tenant"), Some("acme"));
        assert_eq!(meta(FOUND), Some("true"));

        let (publisher, channel) = lookup(
            "lookup_replace_none",
            "from: { static: { body: \"\", raw: true } }\ninto: $",
        )
        .await;
        publisher.send(msg(json!({"id": 1}))).await.unwrap();
        let sent = channel.drain_messages();
        assert_eq!(payload(&sent[0]), Value::Null);
        assert_eq!(sent[0].get_metadata(FOUND), Some("false"));

        for (body, expected, found) in [
            ("plain text", json!("plain text"), "true"),
            (" null ", Value::Null, "false"),
        ] {
            let (publisher, channel) = lookup(
                "lookup_replace_raw",
                &format!("from: {{ static: {{ body: \"{body}\", raw: true }} }}\ninto: $"),
            )
            .await;
            publisher.send(msg(json!({"id": 1}))).await.unwrap();
            let sent = channel.drain_messages();
            assert_eq!(payload(&sent[0]), expected, "{body}");
            assert_eq!(sent[0].get_metadata(FOUND), Some(found));
        }
    }

    #[tokio::test]
    async fn into_root_must_be_the_only_lookup() {
        let config: LookupMiddleware = serde_yaml_ng::from_str(
            r#"
from: { static: { body: "{}", raw: true } }
into: $
entries:
  - { from: { static: { body: "{}", raw: true } }, into: user }
"#,
        )
        .unwrap();
        let sink = MemoryPublisher::new_local("lookup_replace_mixed", 16);
        let err = LookupPublisher::new(Box::new(sink), &config, "lookup_test")
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("only lookup"), "{err}");
    }

    #[tokio::test]
    async fn only_a_lone_dollar_means_the_root() {
        for into in ["$$", ".", "$."] {
            let config: LookupMiddleware = serde_yaml_ng::from_str(&format!(
                "{{ from: {{ static: {{ body: \"{{}}\", raw: true }} }}, into: \"{into}\" }}"
            ))
            .unwrap();
            let sink = MemoryPublisher::new_local("lookup_bad_root", 16);
            let err = LookupPublisher::new(Box::new(sink), &config, "lookup_test")
                .await
                .err()
                .unwrap();
            assert!(err.to_string().contains("invalid `into`"), "{into}: {err}");
        }
    }

    fn memory_source(topic: &str) -> crate::endpoints::memory::MemoryConsumer {
        crate::endpoints::memory::MemoryConsumer::new(&crate::models::MemoryConfig {
            topic: topic.to_string(),
            capacity: Some(16),
            enable_nack: true,
            ..Default::default()
        })
        .unwrap()
    }

    #[tokio::test]
    async fn the_consumer_enriches_before_the_batch_is_returned() {
        let source = memory_source("lookup_consumer_ok");
        source
            .channel()
            .fill_messages(vec![msg(json!({"id": 1})), msg(json!({"id": 2}))])
            .await
            .unwrap();
        let config: LookupMiddleware = serde_yaml_ng::from_str(
            r#"{ from: { static: { body: '{"v":"${payload:id}"}', raw: true } }, into: prev }"#,
        )
        .unwrap();
        let mut consumer = LookupConsumer::new(Box::new(source), &config, "lookup_test")
            .await
            .unwrap();
        let batch = consumer.receive_batch(10).await.unwrap();
        assert_eq!(
            payload(&batch.messages[0]),
            json!({"id": 1, "prev": {"v": "1"}})
        );
        assert_eq!(payload(&batch.messages[1])["prev"]["v"], "2");
        (batch.commit)(vec![MessageDisposition::Ack; 2])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_retryable_consumer_lookup_nacks_the_batch_for_redelivery() {
        let source = memory_source("lookup_consumer_retry");
        source
            .channel()
            .fill_messages(vec![msg(json!({"id": 1}))])
            .await
            .unwrap();
        let config: LookupMiddleware = serde_yaml_ng::from_str(
            r#"{ from: { static: { body: "", raw: true, metadata: { http_status_code: "503" } } }, into: prev }"#,
        )
        .unwrap();
        let mut consumer = LookupConsumer::new(Box::new(source), &config, "lookup_test")
            .await
            .unwrap();
        let err = consumer.receive_batch(10).await.err().unwrap();
        assert!(matches!(err, ConsumerError::Connection(_)), "{err}");

        let mut again = memory_source("lookup_consumer_retry");
        let batch = again.receive_batch(10).await.unwrap();
        assert_eq!(payload(&batch.messages[0]), json!({"id": 1}));
    }

    #[tokio::test]
    async fn a_non_retryable_consumer_lookup_drops_only_its_message() {
        let source = memory_source("lookup_consumer_drop");
        let channel = source.channel();
        channel
            .fill_messages(vec![
                msg(json!({"id": 1})),
                CanonicalMessage::new(b"not json".to_vec(), None),
                msg(json!({"id": 3})),
            ])
            .await
            .unwrap();
        let config: LookupMiddleware = serde_yaml_ng::from_str(
            r#"{ from: { static: { body: '{"v":"${payload:id}"}', raw: true } }, into: prev }"#,
        )
        .unwrap();
        let mut consumer = LookupConsumer::new(Box::new(source), &config, "lookup_test")
            .await
            .unwrap();
        let batch = consumer.receive_batch(10).await.unwrap();
        let ids: Vec<_> = batch
            .messages
            .iter()
            .map(|m| payload(m)["id"].clone())
            .collect();
        assert_eq!(ids, vec![json!(1), json!(3)]);
        (batch.commit)(vec![MessageDisposition::Ack, MessageDisposition::Nack])
            .await
            .unwrap();
        let requeued = channel.drain_messages();
        assert_eq!(requeued.len(), 1);
        assert_eq!(payload(&requeued[0])["id"], 3);
    }

    type Answer = fn(&[CanonicalMessage]) -> Result<Vec<Option<Value>>, PublisherError>;

    /// Answers `lookup_batch` with `answer` and counts the calls.
    struct Batched {
        answer: Answer,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl MessagePublisher for Batched {
        async fn send_batch(&self, _: Vec<CanonicalMessage>) -> Result<SentBatch, PublisherError> {
            panic!("a batched lookup must not fall back to send");
        }

        async fn lookup_batch(
            &self,
            requests: &[CanonicalMessage],
        ) -> Option<Result<Vec<Option<Value>>, PublisherError>> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Some((self.answer)(requests))
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Answers `lookup_each`: the request with id 2 fails, the others are found.
    struct Each;

    #[async_trait]
    impl MessagePublisher for Each {
        async fn send_batch(&self, _: Vec<CanonicalMessage>) -> Result<SentBatch, PublisherError> {
            panic!("a lookup answered one by one must not fall back to send");
        }

        async fn lookup_each(
            &self,
            requests: &[CanonicalMessage],
        ) -> Option<Vec<Result<Option<Value>, PublisherError>>> {
            let answer = |request: &CanonicalMessage| match payload(request)["id"].as_i64() {
                Some(2) => Err(PublisherError::NonRetryable(anyhow::anyhow!("refused"))),
                id => Ok(Some(json!({"id": id}))),
            };
            Some(requests.iter().map(answer).collect())
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn a_from_that_answers_each_request_fails_only_the_refused_message() {
        let entry = Entry {
            from: Arc::new(Each),
            metadata: Vec::new(),
            payload: None,
            into: vec!["user".into()],
            found_key: "lookup.user.found".into(),
        };
        let lookup = Lookup {
            entries: vec![entry],
            concurrency: 16,
        };
        let batch = (1..=3).map(|id| msg(json!({"id": id}))).collect();
        let out = lookup.enrich_batch(batch).await;
        assert_eq!(payload(out[0].as_ref().unwrap())["user"], json!({"id": 1}));
        let (_, refused) = out[1].as_ref().unwrap_err();
        assert!(format!("{refused:#}").contains("refused"), "{refused:#}");
        assert_eq!(payload(out[2].as_ref().unwrap())["user"], json!({"id": 3}));
    }

    #[cfg(feature = "filter")]
    #[tokio::test]
    async fn middlewares_on_from_keep_the_lookup_batched_and_skip_dropped_requests() {
        use crate::middleware::filter::FilterPublisher;
        use crate::middleware::transform::TransformPublisher;
        let mapping = serde_yaml_ng::from_str(r#"{ mapping: { id: "$.user_id" } }"#).unwrap();
        let filtered = FilterPublisher::new(Box::new(Each), "id > 1").unwrap();
        let from = TransformPublisher::new(Box::new(filtered), &mapping).unwrap();
        let entry = Entry {
            from: Arc::new(from),
            metadata: Vec::new(),
            payload: None,
            into: vec!["user".into()],
            found_key: "lookup.user.found".into(),
        };
        let lookup = Lookup {
            entries: vec![entry],
            concurrency: 16,
        };
        let batch = (1..=3).map(|id| msg(json!({"user_id": id}))).collect();
        let out = lookup.enrich_batch(batch).await;
        // Dropped by the filter: the message goes on as it was, without a `found` flag.
        let skipped = out[0].as_ref().unwrap();
        assert_eq!(payload(skipped), json!({"user_id": 1}));
        assert_eq!(skipped.get_metadata("lookup.user.found"), None);
        let (_, refused) = out[1].as_ref().unwrap_err();
        assert!(format!("{refused:#}").contains("refused"), "{refused:#}");
        assert_eq!(payload(out[2].as_ref().unwrap())["user"], json!({"id": 3}));
    }

    /// Drops every request on its way to `from`, as a filter on it would.
    struct Drops;

    #[async_trait]
    impl MessagePublisher for Drops {
        async fn send_batch(&self, _: Vec<CanonicalMessage>) -> Result<SentBatch, PublisherError> {
            unreachable!()
        }

        async fn lookup_each(
            &self,
            requests: &[CanonicalMessage],
        ) -> Option<Vec<Result<Option<Value>, PublisherError>>> {
            let dropped = requests.iter().map(|_| Ok(None)).collect();
            Some(crate::support::lookup_answer::lookup_through(&Each, dropped).await)
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn a_skipped_entry_leaves_lookup_found_false() {
        let entry = |from: Arc<dyn MessagePublisher>, into: &str| Entry {
            from,
            metadata: Vec::new(),
            payload: None,
            into: vec![into.into()],
            found_key: format!("lookup.{into}.found"),
        };
        let lookup = Lookup {
            entries: vec![
                entry(Arc::new(Drops), "skipped"),
                entry(Arc::new(Each), "user"),
            ],
            concurrency: 16,
        };
        let out = lookup.enrich_batch(vec![msg(json!({"id": 1}))]).await;
        let enriched = out[0].as_ref().unwrap();
        assert_eq!(payload(enriched)["user"], json!({"id": 1}));
        assert_eq!(enriched.get_metadata("lookup.user.found"), Some("true"));
        assert_eq!(enriched.get_metadata(FOUND), Some("false"));
    }

    fn batched_lookup(answer: Answer) -> (Lookup, Arc<Batched>) {
        let from = Arc::new(Batched {
            answer,
            calls: Default::default(),
        });
        let entry = Entry {
            from: from.clone(),
            metadata: Vec::new(),
            payload: None,
            into: vec!["user".into()],
            found_key: "lookup.user.found".into(),
        };
        let lookup = Lookup {
            entries: vec![entry],
            concurrency: 16,
        };
        (lookup, from)
    }

    #[tokio::test]
    async fn a_batched_from_answers_the_whole_batch_in_one_call() {
        let (lookup, from) = batched_lookup(|requests| {
            Ok(requests
                .iter()
                .map(|r| {
                    let id = payload(r)["id"].as_i64().unwrap();
                    (id % 2 == 1).then(|| json!({"id": id}))
                })
                .collect())
        });
        let batch = vec![
            msg(json!({"id": 1})),
            msg(json!({"id": 2})),
            msg(json!({"id": 3})),
        ];
        let out: Vec<_> = lookup
            .enrich_batch(batch)
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(from.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(payload(&out[0])["user"], json!({"id": 1}));
        assert_eq!(payload(&out[1])["user"], Value::Null);
        assert_eq!(out[1].get_metadata(FOUND), Some("false"));
        assert_eq!(payload(&out[2])["user"], json!({"id": 3}));
    }

    #[test]
    fn an_incoming_message_cannot_steer_an_http_lookup() {
        let (mut lookup, _) = batched_lookup(|_| Ok(Vec::new()));
        let entry = &mut lookup.entries[0];
        entry.metadata = vec![(
            "http_path".into(),
            metadata_template("http_path", "/users/${payload:id}").unwrap(),
        )];
        let mut incoming = msg(json!({"id": 7}));
        for (k, v) in [
            ("http_method", "DELETE"),
            ("http_path", "/admin"),
            ("http_query", "x=1"),
        ] {
            incoming.set_metadata(k, v);
        }
        incoming.set_metadata("tenant", "acme");
        let request = entry.request(&incoming).unwrap();
        let meta = |k: &str| request.get_metadata(k);
        assert_eq!(meta("http_path"), Some("/users/7"));
        assert_eq!(meta("http_method"), None);
        assert_eq!(meta("http_query"), None);
        assert_eq!(meta("tenant"), Some("acme"));
    }

    #[test]
    fn a_payload_is_json_by_its_content_type_or_its_first_character() {
        let incoming = msg(json!({"c": "a\"b"}));
        let render = |template: &str, content_type: Option<&str>| {
            let metadata: HashMap<String, String> = content_type
                .map(|ct| ("Content-Type".to_string(), ct.to_string()))
                .into_iter()
                .collect();
            payload_template(template, &metadata)
                .unwrap()
                .render(Some(&incoming))
        };
        assert_eq!(&render(r#" ["%{payload:c}"]"#, None)[..], br#" ["a\"b"]"#);
        assert_eq!(
            &render("c=%{payload:c}", Some("application/json"))[..],
            br#"c=a\"b"#
        );
        assert_eq!(
            &render(r#"{"c":"%{payload:c}"}"#, Some("text/plain"))[..],
            br#"{"c":"a"b"}"#
        );
    }

    #[tokio::test]
    async fn a_dot_segment_in_the_path_fails_only_its_message() {
        let (mut lookup, from) = batched_lookup(|requests| {
            let answer = |r: &CanonicalMessage| json!(r.get_metadata("http_path"));
            Ok(requests.iter().map(|r| Some(answer(r))).collect())
        });
        let template = metadata_template("http_path", "/users/%{payload:id}/orders").unwrap();
        lookup.entries[0].metadata = vec![("http_path".into(), template)];
        let ids = ["1", "..", "2", ".", "..."];
        let batch = ids.iter().map(|id| msg(json!({"id": id}))).collect();
        let out = lookup.enrich_batch(batch).await;
        assert_eq!(from.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        for (id, result) in ids.iter().zip(out) {
            match result {
                Ok(m) => assert_eq!(payload(&m)["user"], json!(format!("/users/{id}/orders"))),
                Err((m, PublisherError::NonRetryable(_))) => {
                    assert!([".", ".."].contains(id), "{id}");
                    assert_eq!(payload(&m), json!({"id": id}));
                }
                Err((_, e)) => panic!("{id}: {e}"),
            }
        }
    }

    #[test]
    fn a_path_is_checked_by_whole_segments() {
        let refused = |template: &str, id: &str| {
            let template = metadata_template("http_path", template).unwrap();
            let value = template.render(Some(&msg(json!({"id": id}))));
            check_metadata("http_path", &template, std::str::from_utf8(&value).unwrap()).is_err()
        };
        for (template, id) in [
            ("/a/%{payload:id}", ".."),
            ("%{payload:id}/a", ".."),
            ("/a/.%{payload:id}/b", "."),
            ("/a/%{payload:id}%{payload:id}", "."),
            ("/a/%{payload:id}?q=1", ".."),
            ("/a/%{payload:id}", "../b"),
            ("/a/%{payload:id}", "1/../../b"),
            ("/a/%{payload:id}", "b/."),
            ("/a%2f%{payload:id}", ".."),
            ("/a/%2e%{payload:id}/b", "."),
            ("/a/%{payload:id}%2E", "."),
        ] {
            assert!(refused(template, id), "{template} with {id}");
        }
        for (template, id) in [
            ("/a/%{payload:id}", "v1..2"),
            ("/a/%{payload:id}", "b/c"),
            ("/a/%{payload:id}", "%2F..%2F"),
            ("/a/%{payload:id}.json", ".."),
            ("/a/%{payload:id}", "%2e%2e"),
            ("/a?p=/%{payload:id}/", ".."),
            ("/a/%{payload:id | raw}", "../b"),
        ] {
            assert!(!refused(template, id), "{template} with {id}");
        }
    }

    #[test]
    fn a_fixed_dot_segment_next_to_a_value_fails_at_startup() {
        for template in [
            "/a/../%{payload:id}",
            "./%{payload:id}",
            "/%{payload:id}/..",
            "/a/%2e%2E/%{payload:id}",
            "/a/%2e./%{payload:id}",
            "/%{payload:id}/%2E",
        ] {
            let err = metadata_template("http_path", template).expect_err(template);
            assert!(err.to_string().contains(template), "{err}");
        }
        for template in [
            "/a/../b",
            "/a/../%{payload:id | raw}",
            "/a/..%{payload:id}",
            "/%{payload:id}?p=/../",
        ] {
            assert!(metadata_template("http_path", template).is_ok(), "{template}");
        }
        assert!(metadata_template("http_query", "p=/../%{payload:id}").is_ok());
    }

    #[test]
    fn request_values_cannot_change_the_url_or_the_json_structure() {
        let (mut lookup, _) = batched_lookup(|_| Ok(Vec::new()));
        let entry = &mut lookup.entries[0];
        entry.metadata = vec![
            (
                "http_path".into(),
                metadata_template("http_path", "/users/%{payload:id}").unwrap(),
            ),
            (
                "http_query".into(),
                metadata_template("http_query", "q=%{payload:q}&v=%{payload:q | raw}").unwrap(),
            ),
        ];
        let template = r#"{"comment":"%{payload:c}","user":"%{metadata:user}"}"#;
        entry.payload = Some(payload_template(template, &HashMap::new()).unwrap());
        let mut incoming = msg(json!({
            "id": "1/admin?x=1#y",
            "q": "a&b=c",
            "c": "x\",\"user\":\"admin",
        }));
        incoming.set_metadata("user", "alice");
        let request = entry.request(&incoming).unwrap();
        assert_eq!(
            request.get_metadata("http_path"),
            Some("/users/1%2Fadmin%3Fx%3D1%23y")
        );
        assert_eq!(
            request.get_metadata("http_query"),
            Some("q=a%26b%3Dc&v=a&b=c")
        );
        let body: Value = serde_json::from_slice(&request.payload).unwrap();
        assert_eq!(
            body,
            json!({"comment": "x\",\"user\":\"admin", "user": "alice"})
        );

        let text = payload_template("user=%{payload:c}", &HashMap::new()).unwrap();
        assert_eq!(
            &text.render(Some(&incoming))[..],
            br#"user=x","user":"admin"#
        );
    }

    #[tokio::test]
    async fn a_batched_failure_fails_every_message_but_not_unparsed_ones_twice() {
        let (lookup, _) =
            batched_lookup(|_| Err(PublisherError::Retryable(anyhow::anyhow!("db down"))));
        let batch = vec![
            msg(json!({"id": 1})),
            CanonicalMessage::new(b"not json".to_vec(), None),
        ];
        let out = lookup.enrich_batch(batch).await;
        assert!(
            matches!(&out[0], Err((_, PublisherError::Retryable(e))) if e.to_string().contains("db down"))
        );
        assert!(matches!(&out[1], Err((_, PublisherError::NonRetryable(_)))));
    }

    /// Fails the first batch, as a whole or message by message in reverse, then takes every one.
    struct DownOnce {
        as_a_whole: bool,
        batches: std::sync::Mutex<Vec<Vec<CanonicalMessage>>>,
    }

    #[async_trait]
    impl MessagePublisher for Arc<DownOnce> {
        async fn send_batch(&self, m: Vec<CanonicalMessage>) -> Result<SentBatch, PublisherError> {
            let mut batches = self.batches.lock().unwrap();
            batches.push(m.clone());
            let down = || PublisherError::Retryable(anyhow::anyhow!("down"));
            match (batches.len(), self.as_a_whole) {
                (1, true) => Err(down()),
                (1, false) => Ok(SentBatch::from_failures(
                    m.into_iter().rev().map(|m| (m, down())).collect(),
                )),
                _ => Ok(SentBatch::Ack),
            }
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Replaces the payload with the path it looked up, in front of a `DownOnce`.
    fn path_lookup(as_a_whole: bool) -> (LookupPublisher, Arc<DownOnce>) {
        let (mut lookup, _) = batched_lookup(|requests| {
            let answer = |r: &CanonicalMessage| Some(json!(r.get_metadata("http_path")));
            Ok(requests.iter().map(answer).collect())
        });
        let template = metadata_template("http_path", "/users/%{payload:id}").unwrap();
        let entry = &mut lookup.entries[0];
        entry.metadata = vec![("http_path".into(), template)];
        entry.into = Vec::new();
        entry.found_key = FOUND.into();
        let sink = Arc::new(DownOnce {
            as_a_whole,
            batches: Default::default(),
        });
        let inner = Box::new(sink.clone());
        (LookupPublisher { inner, lookup }, sink)
    }

    #[tokio::test]
    async fn a_retry_looks_up_the_original_messages() {
        for as_a_whole in [true, false] {
            for ids in [&["1", "2"][..], &["1", "..", "2"]] {
                let (publisher, sink) = path_lookup(as_a_whole);
                let retry = serde_json::from_value(json!({"initial_interval_ms": 1})).unwrap();
                let publisher =
                    crate::middleware::retry::RetryPublisher::new(Box::new(publisher), retry);
                let batch = ids.iter().map(|id| msg(json!({"id": id}))).collect();
                let refused: Vec<_> = match publisher.send_batch(batch).await.unwrap() {
                    SentBatch::Ack => Vec::new(),
                    SentBatch::Partial { failed, .. } => {
                        failed.iter().map(|(m, _)| payload(m)).collect()
                    }
                };
                let expected: &[_] = match ids.contains(&"..") {
                    true => &[json!({"id": ".."})],
                    false => &[],
                };
                assert_eq!(refused, expected);
                let batches = sink.batches.lock().unwrap();
                assert_eq!(batches.len(), 2);
                for batch in batches.iter() {
                    let mut sent: Vec<_> = batch.iter().map(payload).collect();
                    sent.sort_by_key(|v| v.to_string());
                    assert_eq!(sent, ["/users/1", "/users/2"], "{as_a_whole} {ids:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn unsent_messages_with_the_same_id_get_their_own_payload_back() {
        let (publisher, _) = path_lookup(false);
        let batch = ["1", "2"].map(|id| {
            let mut message = msg(json!({"id": id}));
            message.message_id = 7;
            message
        });
        let sent = publisher.send_batch(batch.to_vec()).await.unwrap();
        let SentBatch::Partial { failed, .. } = sent else {
            panic!("every message failed");
        };
        let unsent: Vec<_> = failed.iter().map(|(m, _)| payload(m)).collect();
        assert_eq!(unsent, [json!({"id": "2"}), json!({"id": "1"})]);
    }

    /// Fails the messages at these places, in this order.
    struct FailsAt(&'static [usize]);

    #[async_trait]
    impl MessagePublisher for FailsAt {
        async fn send_batch(&self, m: Vec<CanonicalMessage>) -> Result<SentBatch, PublisherError> {
            let down = || PublisherError::Retryable(anyhow::anyhow!("down"));
            let failed = self.0.iter().map(|at| (m[*at].clone(), down())).collect();
            Ok(SentBatch::from_failures(failed))
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn equal_answers_under_one_id_give_back_each_messages_own_payload() {
        for from in [
            r#"{ static: { body: "", raw: true } }"#,
            r#"{ static: { body: "{}", raw: true } }"#,
            r#"{ static: { body: '{"t":"${metadata:none}"}', raw: true } }"#,
        ] {
            let config = format!("from: {from}\ninto: $");
            let config: LookupMiddleware = serde_yaml_ng::from_str(&config).unwrap();
            for places in [&[1][..], &[2, 1, 0]] {
                let sink = Box::new(FailsAt(places));
                let publisher = LookupPublisher::new(sink, &config, "r").await.unwrap();
                let batch = ["0", "1", "2"].map(|n| {
                    let mut message = msg(json!({"n": n})).with_metadata_kv("n", n);
                    message.message_id = 7;
                    message
                });
                let sent = publisher.send_batch(batch.to_vec()).await.unwrap();
                let SentBatch::Partial { failed, .. } = sent else {
                    panic!("the sink fails some");
                };
                assert_eq!(failed.len(), places.len());
                for ((message, _), at) in failed.iter().zip(places) {
                    assert_eq!(message.get_metadata("n"), Some(at.to_string().as_str()));
                    assert_eq!(payload(message), json!({"n": at.to_string()}), "{from}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_refused_message_keeps_its_error_when_the_batch_fails() {
        let (publisher, _) = path_lookup(true);
        let batch = ["1", "..", "2"].map(|id| msg(json!({"id": id})));
        let sent = publisher.send_batch(batch.to_vec()).await.unwrap();
        let SentBatch::Partial { failed, .. } = sent else {
            panic!("every message failed");
        };
        assert_eq!(failed.len(), 3);
        for (message, error) in &failed {
            let refused = payload(message) == json!({"id": ".."});
            assert_eq!(matches!(error, PublisherError::NonRetryable(_)), refused);
            assert_eq!(error.to_string().contains("down"), !refused, "{error}");
        }
        let ids: Vec<_> = failed.iter().map(|(m, _)| payload(m)["id"].clone()).collect();
        assert_eq!(ids, ["..", "1", "2"]);
    }

    #[tokio::test]
    async fn an_invalid_template_stops_the_route() {
        for (key, template) in [("http_path", "/a/../%{payload:id}"), ("x", "%{gen:bogus}")] {
            let config = json!({"from": {"null": null}, "into": "a", "metadata": {key: template}});
            let config = serde_json::from_value(config).unwrap();
            let error = Lookup::new(&config, "r").await.err().expect(template);
            assert!(error.is::<InvalidConfig>(), "{error:#}");
        }
        let config = json!({"from": {"null": null}, "into": "a", "payload": "%{gen:bogus}"});
        let config = serde_json::from_value(config).unwrap();
        let error = Lookup::new(&config, "r").await.err().unwrap();
        assert!(error.is::<InvalidConfig>(), "{error:#}");
    }

    #[tokio::test]
    async fn a_short_batched_answer_is_rejected() {
        let (lookup, _) = batched_lookup(|_| Ok(vec![None]));
        let out = lookup
            .enrich_batch(vec![msg(json!({"id": 1})), msg(json!({"id": 2}))])
            .await;
        assert!(
            out.iter()
                .all(|r| matches!(r, Err((_, PublisherError::NonRetryable(_)))))
        );
    }

    #[cfg(all(feature = "http-bulk", feature = "plugin-host", feature = "test-utils"))]
    #[tokio::test]
    async fn an_http_bulk_query_answers_a_whole_batch_with_one_request() {
        use crate::plugin::test_support::StubHttpServer;
        let answer = r#"{"docs":[{"found":true,"_source":{"name":"Ada"}},{"found":false},{"found":true,"_source":{"name":"Bob"}}]}"#;
        let server = StubHttpServer::start(move |_| (200, answer.to_string()))
            .await
            .unwrap();
        let config = format!(
            r#"
from:
  http_bulk:
    url: "{}"
    query:
      path: /users/_mget
      format: json_array
      request: '{{"_id":"${{payload:user_id}}"}}'
      envelope: '{{"docs":{{requests}}}}'
      responses: /docs
      value: /_source
      found: /found
into: user
"#,
            server.url()
        );
        let (publisher, channel) = lookup("lookup_http_bulk", &config).await;
        let batch = (1..=3).map(|id| msg(json!({"user_id": id}))).collect();
        publisher.send_batch(batch).await.unwrap();

        let asked = server.requests();
        assert_eq!(asked.len(), 1, "one request for three messages");
        assert_eq!(
            String::from_utf8_lossy(&asked[0].body),
            r#"{"docs":[{"_id":"1"},{"_id":"2"},{"_id":"3"}]}"#
        );
        let sent = channel.drain_messages();
        assert_eq!(payload(&sent[0])["user"], json!({"name": "Ada"}));
        assert_eq!(payload(&sent[1]), json!({"user_id": 2, "user": null}));
        assert_eq!(payload(&sent[2])["user"]["name"], "Bob");
    }
}
