//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! What the configuration of an endpoint says about replay, delivery and failed sends. The
//! route asks here, and a custom endpoint answers through its factory.

use super::*;
use crate::models::NameBy;
use crate::route::{TransientPublishFailurePolicy, get_endpoint};
use tracing::info;

/// Inputs that forget a message once they hand it over, so a crash in the route loses it.
pub(crate) fn source_is_at_most_once(endpoint_type: &EndpointType) -> bool {
    match endpoint_type {
        EndpointType::ZeroMq(_) => true,
        EndpointType::Nats(config) => config.no_jetstream,
        EndpointType::Mqtt(config) => config.qos == Some(0),
        EndpointType::Http(config) => config.fire_and_forget,
        // A listener cannot tell its client that a frame was rejected.
        EndpointType::WebSocket(_) => true,
        // The dynamic client reads a server stream that has no acknowledgement.
        EndpointType::Grpc(config) => {
            !config.server_mode
                && (config.descriptor_set_bytes.is_some()
                    || config.descriptor_set_path.is_some()
                    || config.reflection)
        }
        EndpointType::Custom { name, config } => crate::extensions::get_endpoint_factory(name)
            .is_some_and(|factory| !factory.acknowledges(config)),
        _ => false,
    }
}

/// Whether every run of this input reads the full data set from the start. `false` unless the
/// configuration shows it: no saved position, nothing consumed, no dedup across runs.
/// `no_resume` ignores saved checkpoints where the consumer applies it.
pub(crate) fn source_replays_from_start(
    endpoint: &Endpoint,
    no_resume: bool,
    depth: usize,
) -> bool {
    const MAX_DEPTH: usize = 16;
    let no_resume =
        no_resume && crate::endpoints::backends::input_applies_no_resume(&endpoint.endpoint_type);
    // A checkpoint opens only with both a cursor id and a store.
    let unsaved = |cursor_id: &Option<String>, store: &Option<String>| {
        no_resume || cursor_id.is_none() || store.is_none()
    };
    if depth > MAX_DEPTH
        || endpoint
            .middlewares
            .iter()
            .any(|middleware| matches!(middleware, Middleware::Deduplication(_)))
    {
        return false;
    }
    match &endpoint.endpoint_type {
        EndpointType::File(config) => matches!(
            config.mode,
            None | Some(crate::models::FileConsumerMode::Consume { delete: false })
        ),
        EndpointType::Static(_) => true,
        EndpointType::ObjectStore(config) => unsaved(&config.cursor_id, &config.checkpoint_store),
        EndpointType::HttpBulk(config) => config.read.as_ref().is_some_and(|read| {
            read.stream.is_none()
                && read.cursor.start.is_none()
                && unsaved(&read.cursor_id, &read.checkpoint_store)
        }),
        EndpointType::Meilisearch(config) => unsaved(&config.cursor_id, &config.checkpoint_store),
        EndpointType::Qdrant(config) => unsaved(&config.cursor_id, &config.checkpoint_store),
        // Without `cursor_id` the cursor is only kept across reconnects of one run.
        EndpointType::Sqlx(config) => {
            config.cursor_column.is_some()
                && (no_resume || config.cursor_id.is_none())
                && config.publication.is_none()
                && !config.delete_after_read
        }
        EndpointType::ClickHouse(config) => {
            config.cursor_column.is_some() && unsaved(&config.cursor_id, &config.checkpoint_store)
        }
        EndpointType::MongoDb(config) => {
            config.resolved_consume() == crate::models::MongoConsume::Snapshot
        }
        // A snapshot creates no slot; only a checkpoint store would save its backfill progress.
        EndpointType::PostgresCdc(config) => {
            config.consume == Some(crate::models::PostgresConsume::Snapshot)
                && config.checkpoint_store.is_none()
        }
        EndpointType::Sequence(config) => {
            config.cursor_id.is_none()
                && config
                    .endpoints
                    .iter()
                    .all(|endpoint| source_replays_from_start(endpoint, false, depth + 1))
        }
        EndpointType::Ref(name) => get_endpoint(name)
            .is_some_and(|referenced| source_replays_from_start(&referenced, no_resume, depth + 1)),
        EndpointType::Custom { name, config } => crate::extensions::get_endpoint_factory(name)
            .is_some_and(|factory| factory.replays_from_start(config)),
        _ => false,
    }
}

/// Whether this input durably saves how far it has read: a checkpoint or a replication slot.
/// `sequence` children ignore `no_resume`, so they are checked without it.
pub(crate) fn input_saves_position(endpoint: &Endpoint, no_resume: bool, depth: usize) -> bool {
    const MAX_DEPTH: usize = 16;
    let no_resume =
        no_resume && crate::endpoints::backends::input_applies_no_resume(&endpoint.endpoint_type);
    let saved = |cursor_id: &Option<String>, store: &Option<String>| {
        !no_resume && cursor_id.is_some() && store.is_some()
    };
    match &endpoint.endpoint_type {
        _ if depth > MAX_DEPTH => false,
        EndpointType::PostgresCdc(config) => !config.temporary_slot,
        EndpointType::Sqlx(config) => {
            config.publication.is_some()
                || (!no_resume && config.cursor_id.is_some() && config.cursor_column.is_some())
        }
        EndpointType::MongoDb(config) => {
            !no_resume
                && config.cursor_id.is_some()
                && matches!(
                    config.resolved_consume(),
                    crate::models::MongoConsume::CaptureNew
                        | crate::models::MongoConsume::CaptureAll
                )
        }
        EndpointType::ClickHouse(config) => saved(&config.cursor_id, &config.checkpoint_store),
        EndpointType::ObjectStore(config) => saved(&config.cursor_id, &config.checkpoint_store),
        EndpointType::HttpBulk(config) => config
            .read
            .as_ref()
            .is_some_and(|read| saved(&read.cursor_id, &read.checkpoint_store)),
        EndpointType::Meilisearch(config) => saved(&config.cursor_id, &config.checkpoint_store),
        EndpointType::Qdrant(config) => saved(&config.cursor_id, &config.checkpoint_store),
        EndpointType::Sequence(config) => {
            (config.cursor_id.is_some() && config.checkpoint_store.is_some())
                || config
                    .endpoints
                    .iter()
                    .any(|endpoint| input_saves_position(endpoint, false, depth + 1))
        }
        EndpointType::Ref(name) => get_endpoint(name)
            .is_some_and(|referenced| input_saves_position(&referenced, no_resume, depth + 1)),
        _ => false,
    }
}

/// Applies `rewrite` to every sink a publish can reach (fanout, switch, request, ref, dlq)
/// and collects what it reports; a ref is inlined only when one of its sinks changed.
pub(crate) fn rewrite_sinks(
    endpoint: &mut Endpoint,
    depth: usize,
    rewrite: &mut dyn FnMut(&mut Endpoint) -> Option<String>,
) -> Vec<String> {
    if depth > 16 {
        return Vec::new();
    }
    let mut changed: Vec<String> = Vec::new();
    for middleware in endpoint.middlewares.iter_mut() {
        if let Middleware::Dlq(config) = middleware {
            changed.extend(rewrite_sinks(&mut config.endpoint, depth + 1, rewrite));
        }
    }
    changed.extend(match &mut endpoint.endpoint_type {
        legs @ (EndpointType::Fanout(_) | EndpointType::Switch(_) | EndpointType::Request(_)) => {
            (legs.output_legs_mut().into_iter())
                .flat_map(|output| rewrite_sinks(output, depth + 1, rewrite))
                .collect()
        }
        EndpointType::Ref(name) => match get_endpoint(name) {
            // Merged as publisher creation does: the ref's middlewares wrap the target's.
            Some(mut resolved) if endpoint.handler.is_none() || resolved.handler.is_none() => {
                let changed = rewrite_sinks(&mut resolved, depth + 1, rewrite);
                if !changed.is_empty() {
                    resolved.middlewares.append(&mut endpoint.middlewares);
                    resolved.handler = resolved.handler.take().or(endpoint.handler.take());
                    *endpoint = resolved;
                }
                changed
            }
            _ => Vec::new(),
        },
        _ => rewrite(endpoint).into_iter().collect(),
    });
    changed
}

/// Turns fsync off for local object-store sinks that leave it unset, name by write time and
/// sit behind an input that replays everything each run: a rerun rewrites what a crash lost.
pub(crate) fn relax_object_store_fsync(
    route_name: &str,
    input: &Endpoint,
    output: &Endpoint,
    source_has_position: bool,
    no_resume: bool,
) -> Option<Endpoint> {
    if !source_replays_from_start(input, no_resume, 0) {
        return None;
    }
    let mut output = output.clone();
    let urls = rewrite_sinks(
        &mut output,
        0,
        &mut |endpoint| match &mut endpoint.endpoint_type {
            EndpointType::ObjectStore(config)
                if config.fsync.is_none()
                    && config.url.starts_with("file:")
                    && config.resolved_name_by(source_has_position) == NameBy::WriteTime =>
            {
                config.fsync = Some(crate::models::ObjectStoreFsync::Off);
                Some(config.url.clone())
            }
            _ => None,
        },
    );
    if urls.is_empty() {
        return None;
    }
    info!(
        route = route_name,
        urls = ?urls,
        "The input replays from the start each run, so write-time named object-store sinks skip fsync; set `fsync: batch` to sync anyway"
    );
    Some(output)
}

/// Moves appending `file` sinks with `fsync: off` to `periodic` when the input saves its
/// position, so a saved position never covers data a power loss can still undo.
pub(crate) fn sync_file_sinks_behind_saved_position(
    route_name: &str,
    input: &Endpoint,
    output: &Endpoint,
    source_has_position: bool,
    no_resume: bool,
) -> Option<Endpoint> {
    fn visit(endpoint: &mut Endpoint, source_has_position: bool, depth: usize) -> Vec<String> {
        rewrite_sinks(
            endpoint,
            depth,
            &mut |endpoint| match &mut endpoint.endpoint_type {
                EndpointType::File(config) => {
                    // A pipe or terminal cannot be synced; part files always sync.
                    let not_a_file = std::fs::metadata(&config.path).is_ok_and(|m| !m.is_file());
                    if config.fsync != crate::models::FileFsync::Off
                        || not_a_file
                        || config.resolved_name_by(source_has_position) == NameBy::SourcePosition
                    {
                        None
                    } else {
                        config.fsync = crate::models::FileFsync::Periodic;
                        Some(config.path.clone())
                    }
                }
                _ => None,
            },
        )
    }

    if !input_saves_position(input, no_resume, 0) {
        return None;
    }
    let mut output = output.clone();
    let paths = visit(&mut output, source_has_position, 0);
    if paths.is_empty() {
        return None;
    }
    info!(
        route = route_name,
        paths = ?paths,
        "The input saves its read position, so file sinks with `fsync: off` use `fsync: periodic`; a power loss would otherwise leave the saved position ahead of the written data"
    );
    Some(output)
}

/// The `mqb.src.*` family a positioned input stamps; see [`supports_source_metadata`].
pub(crate) fn source_position_prefix(endpoint_type: &EndpointType) -> Option<&'static str> {
    match endpoint_type {
        EndpointType::Kafka(_) => Some("mqb.src.kafka_"),
        EndpointType::PostgresCdc(_) => Some("mqb.src.postgres_"),
        EndpointType::Sqlx(config) if config.publication.is_some() => Some("mqb.src.postgres_"),
        EndpointType::Sqlx(config) if config.cursor_column.is_some() => Some("mqb.src.sqlx_"),
        EndpointType::MongoDb(_) if supports_source_metadata(endpoint_type) => {
            Some("mqb.src.mongodb_")
        }
        EndpointType::File(_) => Some("mqb.src.file_"),
        _ => None,
    }
}

/// Whether the input deduplicates on `message_id` although it mints a fresh one per read.
pub(crate) fn dedup_keys_on_minted_message_id(input: &Endpoint) -> bool {
    let default_key = input.middlewares.iter().any(|middleware| {
        matches!(middleware, Middleware::Deduplication(config) if config.key.is_none())
    });
    default_key
        && match &input.endpoint_type {
            EndpointType::File(_)
            | EndpointType::ObjectStore(_)
            | EndpointType::Aws(_)
            | EndpointType::IbmMq(_)
            | EndpointType::ZeroMq(_)
            | EndpointType::ClickHouse(_) => true,
            // Only the queue mode reads back the id the publisher stored.
            EndpointType::MongoDb(config) => {
                config.resolved_consume() != crate::models::MongoConsume::Consumer
            }
            _ => false,
        }
}

/// The mechanism that makes a replayed write to `output` harmless, if its configuration shows one.
pub(crate) fn idempotent_write(
    output: &EndpointType,
    input: Option<&EndpointType>,
) -> Option<&'static str> {
    let source_has_position = input.is_some_and(supports_source_metadata);
    let position_prefix = input.and_then(source_position_prefix);
    // A key built from `mqb.src.*` is only replay-stable when the input stamps that position.
    let replayable = |key: &str| {
        key.match_indices("mqb.src.")
            .all(|(at, _)| position_prefix.is_some_and(|prefix| key[at..].starts_with(prefix)))
    };
    match output {
        EndpointType::MongoDb(config) if config.id_field.as_deref().is_some_and(replayable) => {
            Some("MongoDB unique _id")
        }
        EndpointType::Sqlx(config) => {
            let raw = config.insert_query.as_deref()?;
            if !replayable(raw) {
                return None;
            }
            raw.to_ascii_uppercase()
                .split_once("ON CONFLICT")
                .is_some_and(|(_, conflict_action)| conflict_action.contains("DO NOTHING"))
                .then_some("SQL unique-key conflict handling")
        }
        EndpointType::File(config)
            if config.resolved_name_by(source_has_position) == NameBy::SourcePosition =>
        {
            Some("part names carrying the source range")
        }
        EndpointType::ObjectStore(config)
            if config.resolved_name_by(source_has_position) == NameBy::SourcePosition =>
        {
            Some("object names carrying the source range")
        }
        EndpointType::Custom { name, config }
            if crate::extensions::get_endpoint_factory(name)
                .is_some_and(|factory| factory.idempotent_sink(config)) =>
        {
            Some("custom endpoint's idempotent write")
        }
        _ => None,
    }
}

/// The `load_mode` of a SQL or MongoDB endpoint.
pub(crate) fn load_mode(endpoint: &Endpoint) -> Option<crate::models::SqlLoadMode> {
    match &endpoint.endpoint_type {
        EndpointType::Sqlx(config) => config.load_mode,
        EndpointType::MongoDb(config) => config.load_mode,
        _ => None,
    }
}

/// Whether `input` is a server whose clients wait on an open port and resend what failed; the
/// input itself redelivers nothing.
pub(crate) fn serves_clients(input: &Endpoint) -> bool {
    match resolve_endpoint(input, "").map(|input| input.endpoint_type) {
        Ok(EndpointType::Http(cfg)) => !cfg.fire_and_forget && !cfg.receive_streamable,
        Ok(EndpointType::Grpc(cfg)) => cfg.server_mode,
        Ok(EndpointType::WebSocket(_)) => true,
        _ => false,
    }
}

/// What a route from `input` does when a send fails and could be retried. Only these inputs can
/// reply, because someone waits for an answer.
pub(crate) fn transient_publish_failure_policy(
    input: &Endpoint,
    pass_through_status: bool,
) -> TransientPublishFailurePolicy {
    match resolve_endpoint(input, "").map(|input| input.endpoint_type) {
        Ok(EndpointType::Http(cfg))
            if !cfg.fire_and_forget && !cfg.receive_streamable && pass_through_status =>
        {
            TransientPublishFailurePolicy::ReplyBadGateway
        }
        Ok(EndpointType::Memory(cfg)) if cfg.request_reply && memory::is_in_process(&cfg) => {
            TransientPublishFailurePolicy::ReplyError
        }
        _ => TransientPublishFailurePolicy::StopRoute,
    }
}
