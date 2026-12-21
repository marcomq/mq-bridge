//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! What the configuration of an endpoint says about replay, delivery and failed sends. The
//! route asks here, and a custom endpoint answers through its factory.

use super::*;
use crate::models::{MAX_ENDPOINT_DEPTH, NameBy};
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
    let no_resume =
        no_resume && crate::endpoints::backends::input_applies_no_resume(&endpoint.endpoint_type);
    // A checkpoint opens only with both a cursor id and a store.
    let unsaved = |cursor_id: &Option<String>, store: &Option<String>| {
        no_resume || cursor_id.is_none() || store.is_none()
    };
    if depth > MAX_ENDPOINT_DEPTH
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
    let no_resume =
        no_resume && crate::endpoints::backends::input_applies_no_resume(&endpoint.endpoint_type);
    let saved = |cursor_id: &Option<String>, store: &Option<String>| {
        !no_resume && cursor_id.is_some() && store.is_some()
    };
    match &endpoint.endpoint_type {
        _ if depth > MAX_ENDPOINT_DEPTH => false,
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
    if depth > MAX_ENDPOINT_DEPTH {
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

const KAFKA_POSITION: &str = "mqb.src.kafka_";
const POSTGRES_POSITION: &str = "mqb.src.postgres_";
const MONGODB_POSITION: &str = "mqb.src.mongodb_";
const FILE_POSITION: &str = "mqb.src.file_";
const SQLX_POSITION: &str = "mqb.src.sqlx_";

/// The `mqb.src.*` family an input stamps that
/// [`SourcePosition`](crate::support::source_ranges::SourcePosition) can turn into a replay
/// position. NATS and AMQP also emit provenance under `source_metadata`, but a routing key is
/// not a replayable offset: admitting them would start the route and fail on the first message.
pub(crate) fn source_position_prefix(endpoint_type: &EndpointType) -> Option<&'static str> {
    use crate::models::MongoConsume::{CaptureAll, CaptureNew};
    match endpoint_type {
        EndpointType::Kafka(_) => Some(KAFKA_POSITION),
        EndpointType::PostgresCdc(_) => Some(POSTGRES_POSITION),
        EndpointType::Sqlx(config) if config.publication.is_some() => Some(POSTGRES_POSITION),
        // A polling cursor is itself a replay position, provided it is a unique integer;
        // the reader rejects text and repeated values rather than naming records wrongly.
        EndpointType::Sqlx(config) if config.cursor_column.is_some() => Some(SQLX_POSITION),
        // The change-stream reader positions changes by cluster time and its initial
        // snapshot by `_id` scan index. The `consumer`/`snapshot` readers have neither.
        EndpointType::MongoDb(config)
            if matches!(config.consume, Some(CaptureNew | CaptureAll) | None) =>
        {
            Some(MONGODB_POSITION)
        }
        // Every file mode positions records by index. Only `consume` reproduces that index
        // across runs; the others add a run epoch, which keeps them ordered and distinct
        // but not deduplicated. That is a weaker guarantee, not an invalid setup.
        EndpointType::File(_) => Some(FILE_POSITION),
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

pub(super) fn source_position_unavailable(route_name: &str) -> anyhow::Error {
    anyhow!(
        "[route:{route_name}] 'name_by: source_position' on a file/object_store output requires an input that carries a replay position: kafka, postgres_cdc, sqlx, mongodb (change stream) or file"
    )
}

/// Whether two paths name one file, through a symlink or a hard link too.
fn is_same_file(a: &str, b: &str) -> bool {
    let canonical = |path: &str| std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
    if canonical(a) == canonical(b) {
        return true;
    }
    #[cfg(unix)]
    if let (Ok(a), Ok(b)) = (std::fs::metadata(a), std::fs::metadata(b)) {
        use std::os::unix::fs::MetadataExt;
        return a.dev() == b.dev() && a.ino() == b.ino();
    }
    false
}

/// A `file` route that reads the path it writes would feed itself.
pub(crate) fn check_distinct_files(
    route_name: &str,
    input: &Endpoint,
    output: &Endpoint,
) -> Result<()> {
    // An endpoint that does not resolve is reported where it is built.
    let Ok(input) = resolve_endpoint(input, route_name) else {
        return Ok(());
    };
    let EndpointType::File(source) = &input.endpoint_type else {
        return Ok(());
    };
    let writes_source = output_has_sink(
        route_name,
        output,
        &|sink| matches!(sink, EndpointType::File(sink) if is_same_file(&source.path, &sink.path)),
    );
    if matches!(writes_source, Ok(true)) {
        return Err(crate::errors::InvalidConfig(anyhow!(
            "route '{route_name}': the file source and sink are the same path '{}'; the route would read its own output",
            source.path
        ))
        .into());
    }
    Ok(())
}

/// Rejects a `name_by: source_position` output whose input cannot stamp one. The same check
/// guards [`create_consumer_from_route_with_source_metadata`]; running it first keeps a route
/// that is about to be rejected from opening the sink, which for `file` would create the part
/// directory at `path`.
pub(crate) fn check_source_position_available(
    route_name: &str,
    input: &Endpoint,
    source_metadata_required: bool,
) -> Result<()> {
    if !source_metadata_required {
        return Ok(());
    }
    let resolved = resolve_endpoint(input, route_name)?;
    if !supports_source_metadata(&resolved.endpoint_type) {
        return Err(source_position_unavailable(route_name));
    }
    Ok(())
}

/// Whether the input stamps a replay position; see [`source_position_prefix`].
pub(crate) fn supports_source_metadata(endpoint_type: &EndpointType) -> bool {
    source_position_prefix(endpoint_type).is_some()
}

pub(super) fn source_metadata_requested(endpoint_type: &EndpointType) -> bool {
    match endpoint_type {
        EndpointType::Kafka(config) => config.source_metadata,
        EndpointType::Nats(config) => config.source_metadata,
        EndpointType::Amqp(config) => config.source_metadata,
        EndpointType::PostgresCdc(config) => config.source_metadata,
        EndpointType::MongoDb(config) => config.source_metadata,
        EndpointType::File(config) => config.source_metadata,
        // Provenance only, not a replay position — so `dir_spool` is deliberately absent
        // from `source_position_prefix` above. A chunk name orders the queue but says
        // nothing an idempotent sink could re-derive after the chunk has been drained.
        EndpointType::DirSpool(config) => config.source_metadata,
        EndpointType::Sqlx(config) => config.source_metadata,
        _ => false,
    }
}

/// Whether a route's resolved output contains a sink that names what it writes after the
/// source position, and therefore needs the input to stamp one.
pub fn output_requires_source_metadata(
    route_name: &str,
    endpoint: &Endpoint,
    source_has_position: bool,
) -> Result<bool> {
    output_has_sink(route_name, endpoint, &|endpoint_type| {
        let name_by = match endpoint_type {
            EndpointType::File(config) => config.resolved_name_by(source_has_position),
            EndpointType::ObjectStore(config) => config.resolved_name_by(source_has_position),
            _ => return false,
        };
        name_by == NameBy::SourcePosition
    })
}

/// Whether a keyed sink (Mongo `id_field`, SQL `insert_query`) reads a source position, the way
/// Kafka Connect's JDBC sink keys rows on topic/partition/offset. Unlike positional naming this
/// only asks for the metadata: it is never an error for an input without a position.
pub fn output_keys_on_source_position(route_name: &str, endpoint: &Endpoint) -> Result<bool> {
    const POSITION_KEYS: [&str; 5] = [
        KAFKA_POSITION,
        POSTGRES_POSITION,
        MONGODB_POSITION,
        FILE_POSITION,
        SQLX_POSITION,
    ];
    let reads_position = |template: &str| POSITION_KEYS.iter().any(|key| template.contains(key));
    output_has_sink(route_name, endpoint, &|endpoint_type| match endpoint_type {
        EndpointType::Sqlx(config) => config.insert_query.as_deref().is_some_and(reads_position),
        EndpointType::MongoDb(config) => config.id_field.as_deref().is_some_and(reads_position),
        _ => false,
    })
}

/// Whether a route's resolved output contains an object-store sink that names objects by write
/// time. Key order is the only order a bucket has, and above `concurrency: 1` write order is
/// worker arrival order rather than source order.
pub fn output_has_write_time_named_object_store(
    route_name: &str,
    endpoint: &Endpoint,
    source_has_position: bool,
) -> Result<bool> {
    output_has_sink(
        route_name,
        endpoint,
        &|endpoint_type| matches!(endpoint_type, EndpointType::ObjectStore(config) if config.resolved_name_by(source_has_position) == NameBy::WriteTime),
    )
}

/// Names the middleware on `endpoint` that removes messages from a batch, if any.
///
/// Only a middleware that drops a message outright counts. One that delays, retries or
/// rewrites a message leaves the batch dense, which is what matters here.
fn row_dropping_middleware(endpoint: &Endpoint) -> Option<&'static str> {
    endpoint
        .middlewares
        .iter()
        .find_map(|middleware| match middleware {
            Middleware::Filter(_) => Some("the `filter` middleware"),
            Middleware::Deduplication(_) => Some("the `deduplication` middleware"),
            // One message per group carrying the first member's position, so a group of
            // four leaves three holes behind every survivor.
            Middleware::WeakJoin(_) => Some("the `weak_join` middleware"),
            // A transform with no configured stage never rejects anything.
            Middleware::Transform(config)
                if config.on_error == TransformErrorPolicy::Reject
                    && !(config.mapping.is_empty()
                        && config.expression.is_none()
                        && config.schema.is_none()
                        && config.schema_file.is_none()) =>
            {
                Some("`transform` with `on_error: reject`")
            }
            _ => None,
        })
}

/// Takes a row-dropping route's object-store sinks off `source_position` naming.
///
/// `name_by: auto` resolves to `source_position` whenever the input stamps one, naming each
/// object after a *contiguous* source range. A batch with holes in it is therefore written as
/// one object per surviving run: a filter keeping 80% of rows at random turns one PUT into
/// roughly a hundred, measured at a 220x slowdown. Renumbering positions to close the holes
/// would forge the replay identity the naming exists to provide, so the honest move is to stop
/// claiming it.
///
/// Only `auto` is relaxed — an explicit `source_position`, or the deprecated `idempotency`
/// alias, is a request for replay-safe names, holes and all. The `file` sink is untouched:
/// its `auto` never resolves to `source_position`. A sink behind a `ref` is also left alone,
/// since the referenced endpoint is resolved from the registry when the publisher is built
/// and never sees this copy.
///
/// Returns the rewritten output and the line to tell the operator, or `None` when nothing
/// needed relaxing.
pub fn relax_object_naming(
    route_name: &str,
    source_has_position: bool,
    input: &Endpoint,
    output: &Endpoint,
) -> Result<Option<(Endpoint, String)>> {
    if !source_has_position {
        return Ok(None);
    }

    fn visit(
        route_name: &str,
        endpoint: &mut Endpoint,
        dropped_by: Option<&'static str>,
        depth: usize,
        relaxed: &mut Option<String>,
    ) -> Result<()> {
        if depth > MAX_ENDPOINT_DEPTH {
            return Err(anyhow!(
                "[route:{route_name}] output recursion depth exceeded limit of {MAX_ENDPOINT_DEPTH}"
            ));
        }
        // A dropper anywhere above a sink makes every batch beneath it sparse.
        let mut dropped_by = dropped_by.or_else(|| row_dropping_middleware(endpoint));
        if let EndpointType::Switch(config) = &endpoint.endpoint_type {
            // Either switch mode without a `default` drops whatever matches nothing.
            if config.default.is_none() && !(config.when.is_empty() && config.cases.is_empty()) {
                dropped_by = dropped_by.or(Some("a `switch` with no `default`"));
            }
        }
        match &mut endpoint.endpoint_type {
            EndpointType::ObjectStore(config) => {
                let Some(dropped_by) = dropped_by else {
                    return Ok(());
                };
                if config.name_by != NameBy::Auto || config.idempotency.is_some() {
                    return Ok(());
                }
                config.name_by = NameBy::WriteTime;
                relaxed.get_or_insert_with(|| {
                    format!(
                        "{dropped_by} removes messages from each batch, which would leave every \
                         object covering one contiguous source range and split each batch into \
                         many small objects. Naming objects by write time instead; set \
                         name_by: source_position to keep replay-safe names at that cost."
                    )
                });
            }
            EndpointType::Reader(output) => {
                visit(route_name, output, dropped_by, depth + 1, relaxed)?;
            }
            other => {
                for output in other.output_legs_mut() {
                    visit(route_name, output, dropped_by, depth + 1, relaxed)?;
                }
            }
        }
        Ok(())
    }

    let mut candidate = output.clone();
    let mut relaxed = None;
    let mut resolved_input = input.clone();
    for _ in 0..MAX_ENDPOINT_DEPTH {
        let EndpointType::Ref(name) = &resolved_input.endpoint_type else {
            break;
        };
        let Some(referenced) = get_endpoint(name) else {
            break;
        };
        resolved_input = referenced;
    }
    visit(
        route_name,
        &mut candidate,
        row_dropping_middleware(input).or_else(|| row_dropping_middleware(&resolved_input)),
        0,
        &mut relaxed,
    )?;
    Ok(relaxed.map(|reason| (candidate, reason)))
}

/// Walk a resolved output tree — through `fanout`, `switch`, `reader`, `request` and `ref` —
/// and report whether any leaf sink matches.
fn output_has_sink(
    route_name: &str,
    endpoint: &Endpoint,
    matches_leaf: &dyn Fn(&EndpointType) -> bool,
) -> Result<bool> {
    fn visit(
        route_name: &str,
        endpoint: &Endpoint,
        depth: usize,
        visited_refs: &mut std::collections::HashSet<String>,
        matches_leaf: &dyn Fn(&EndpointType) -> bool,
    ) -> Result<bool> {
        if depth > MAX_ENDPOINT_DEPTH {
            return Err(anyhow!(
                "[route:{route_name}] output recursion depth exceeded limit of {MAX_ENDPOINT_DEPTH}"
            ));
        }
        match &endpoint.endpoint_type {
            EndpointType::Fanout(outputs) => outputs
                .iter()
                .map(|output| visit(route_name, output, depth + 1, visited_refs, matches_leaf))
                .collect::<Result<Vec<_>>>()
                .map(|requirements| requirements.into_iter().any(|required| required)),
            EndpointType::Switch(config) => {
                let cases_required = config
                    .cases
                    .values()
                    .chain(config.when.iter().map(|case| &case.to))
                    .map(|output| visit(route_name, output, depth + 1, visited_refs, matches_leaf))
                    .collect::<Result<Vec<_>>>()?
                    .into_iter()
                    .any(|required| required);
                if cases_required {
                    Ok(true)
                } else {
                    config.default.as_deref().map_or(Ok(false), |output| {
                        visit(route_name, output, depth + 1, visited_refs, matches_leaf)
                    })
                }
            }
            EndpointType::Reader(output) => {
                visit(route_name, output, depth + 1, visited_refs, matches_leaf)
            }
            EndpointType::Request(config) => Ok(visit(
                route_name,
                &config.to,
                depth + 1,
                visited_refs,
                matches_leaf,
            )? || visit(
                route_name,
                &config.forward_to,
                depth + 1,
                visited_refs,
                matches_leaf,
            )?),
            EndpointType::Ref(name) => {
                if !visited_refs.insert(name.clone()) {
                    return Err(anyhow!(
                        "[route:{route_name}] circular output reference detected for endpoint '{name}'"
                    ));
                }
                let referenced = crate::route::get_endpoint(name).ok_or_else(|| {
                    anyhow!("[route:{route_name}] referenced output endpoint '{name}' not found")
                })?;
                let required = visit(
                    route_name,
                    &referenced,
                    depth + 1,
                    visited_refs,
                    matches_leaf,
                );
                visited_refs.remove(name);
                required
            }
            leaf => Ok(matches_leaf(leaf)),
        }
    }

    visit(
        route_name,
        endpoint,
        0,
        &mut std::collections::HashSet::new(),
        matches_leaf,
    )
}

pub(crate) fn output_passes_through_http_status(
    route_name: &str,
    endpoint: &Endpoint,
) -> Result<bool> {
    output_has_sink(
        route_name,
        endpoint,
        &|endpoint_type| {
            !matches!(endpoint_type, EndpointType::Http(cfg) if cfg.pass_through_status)
        },
    )
    .map(|has_non_opted_in_sink| !has_non_opted_in_sink)
}
