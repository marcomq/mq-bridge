//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! The typed half of starting a route: the checks on its configuration, and the parts of a
//! run built from it, handed to the loops in `run.rs`.

use super::*;

/// The checks before a route starts, with their warnings logged. Returns whether the route
/// runs one attempt only, without reconnecting.
pub(in crate::route) fn prepare_start(
    route: &Route,
    name_str: &str,
    no_resume: bool,
) -> anyhow::Result<bool> {
    let shown = route_display_name(name_str);
    // The checks take the key; only their text shows the display name.
    let warnings = route
        .check_with_resume(name_str, None, no_resume)
        .map_err(|e| show_route_error(e, name_str, &shown))?;
    for warning in warnings {
        let warning = show_route_name(warning, name_str, &shown);
        tracing::warn!(route = %shown, "Configuration warning: {}", warning);
    }
    route.check_named_factories().map_err(|e| {
        show_route_error(
            anyhow::anyhow!("[route:{name_str}] {e:#}"),
            name_str,
            &shown,
        )
    })?;
    let relaxed_output = relax_object_naming(
        name_str,
        route.source_has_position(),
        &route.input,
        &route.output,
    )
    .map_err(|e| show_route_error(e, name_str, &shown))?
    .map(|(output, _)| output);
    let inferred_output = relaxed_output.as_ref().unwrap_or(&route.output);
    match route.inferred_delivery(inferred_output) {
        (delivery, Some(mechanism)) => tracing::info!(
            route = %shown,
            delivery = %delivery,
            mechanism,
            "Inferred delivery guarantee from idempotent sink configuration"
        ),
        (delivery, None) => tracing::info!(
            route = %shown,
            delivery = %delivery,
            "Inferred delivery guarantee"
        ),
    }
    // A reconnect would open a fresh transaction while the source resumes past the rolled-back rows.
    Ok(route.output_load_mode().is_some())
}

/// Moves a `transform` that only applies a schema from the front of the input's middlewares,
/// the last to see a message, to the end of the output's, the first. There a CSV or JSON
/// source hands it whole blocks, and the senders run it in parallel. Returns false and
/// changes nothing where the move could change what the route does: with a handler, which
/// would see the rows before the schema, a `dlq` or a custom middleware that dead-letters,
/// which would take the rows it rejects, a `parallel` input, or a `ref`.
pub fn schema_transform_to_output(input: &mut Endpoint, output: &mut Endpoint) -> bool {
    let schema_only = matches!(
        input.middlewares.first(),
        Some(Middleware::Transform(t)) if t.mapping.is_empty()
            && t.expression.is_none()
            && (t.schema.is_some() || t.schema_file.is_some())
    );
    let blocked = matches!(input.endpoint_type, EndpointType::Ref(_))
        || matches!(output.endpoint_type, EndpointType::Ref(_))
        || output.handler.is_some()
        || input
            .middlewares
            .iter()
            .any(|m| matches!(m, Middleware::Parallel(_)))
        || output.middlewares.iter().any(|m| match m {
            Middleware::Dlq(_) => true,
            Middleware::Custom { name, config } => {
                crate::extensions::custom_middleware_factory(name)
                    .is_ok_and(|factory| factory.dead_letters(config))
            }
            _ => false,
        });
    if !schema_only || blocked {
        return false;
    }
    let transform = input.middlewares.remove(0);
    output.middlewares.push(transform);
    true
}

/// Drops the caller registered under `name`, whose route is about to be replaced.
pub(in crate::route) fn forget_caller(name: &str) {
    crate::caller::forget(name);
}

pub(in crate::route) fn is_auth_failure(error: &anyhow::Error) -> bool {
    crate::endpoints::backends::is_authentication_failure(error)
}

pub(in crate::route) fn check_load_mode(route: &Route, name: &str) -> anyhow::Result<()> {
    route.check_load_mode(name, false)
}

pub(in crate::route) async fn run_attempt(
    route: &Route,
    name: &str,
    signals: RunSignals,
    no_resume: bool,
) -> anyhow::Result<bool> {
    route.run_attempt(name, signals, no_resume).await
}

impl Route {
    /// Connects and runs the route once, on the fast path if there is one.
    async fn run_attempt(
        &self,
        name: &str,
        signals: RunSignals,
        no_resume: bool,
    ) -> anyhow::Result<bool> {
        crate::endpoints::check_distinct_files(name, &self.input, &self.output)?;
        if let Some(result) = crate::endpoints::try_run_fast_path_route(
            self,
            name,
            signals.shutdown_rx.clone(),
            signals.ready_tx.clone(),
        )
        .await
        {
            return result;
        }
        let parts = (self.connect(name, no_resume, signals.listener.as_deref())).await?;
        parts.run(name, &self.options, signals).await
    }

    /// Settles this run's output, then creates the publisher and consumer.
    async fn connect(
        &self,
        name: &str,
        no_resume: bool,
        listener: Option<&KeptListener>,
    ) -> anyhow::Result<RouteParts> {
        let source_has_position = self.source_has_position();
        let (mut input, mut output) = (self.input.clone(), self.output.clone());
        let (input, output) = if schema_transform_to_output(&mut input, &mut output) {
            debug!(
                route = name,
                "The input's schema transform runs on the output"
            );
            (&input, &output)
        } else {
            (&self.input, &self.output)
        };
        let base_output = output;
        let relaxed_output;
        let output = match relax_object_naming(name, source_has_position, input, output)? {
            Some((endpoint, reason)) => {
                warn!(route = name, "{reason}");
                relaxed_output = endpoint;
                &relaxed_output
            }
            None => base_output,
        };
        let synced_output;
        let output = match sync_file_sinks_behind_saved_position(
            name,
            input,
            output,
            source_has_position,
            no_resume,
        ) {
            Some(endpoint) => {
                synced_output = endpoint;
                &synced_output
            }
            None => output,
        };
        let unsynced_output;
        let output =
            match relax_object_store_fsync(name, input, output, source_has_position, no_resume) {
                Some(endpoint) => {
                    unsynced_output = endpoint;
                    &unsynced_output
                }
                None => output,
            };
        let source_metadata_required =
            output_requires_source_metadata(name, output, source_has_position)?;
        check_source_position_available(name, input, source_metadata_required)?;
        let source_metadata_required = source_metadata_required
            || (source_has_position && output_keys_on_source_position(name, output)?);
        // A write-time name is minted inside the worker pool, so it is arrival order here
        // whether or not the input could have supplied a position instead. Checked after the
        // relaxation above, so a route it just moved onto write-time names is warned about too.
        if self.options.concurrency > 1
            && output_has_write_time_named_object_store(name, output, source_has_position)?
        {
            warn!(
                route = name,
                concurrency = self.options.concurrency,
                "object_store sink names objects by write time, which this route's worker pool \
                 makes arrival order rather than source order. Replaying a change stream through \
                 the bucket can reorder updates to the same key. Set name_by: source_position \
                 where the input carries a replay position; otherwise concurrency: 1 is the only \
                 remedy."
            );
        }
        let publisher =
            create_publisher_from_route_with_source_position(name, output, source_has_position)
                .await?;
        let transient_failure_policy = transient_publish_failure_policy(
            input,
            output_passes_through_http_status(name, output)?,
        );
        // Last, so a kept listener refuses requests until everything else is there.
        let kept = match listener {
            Some(listener) => listener.take().await,
            None => None,
        };
        let kept_listener = kept.is_some();
        let consumer = match kept {
            Some(consumer) => consumer,
            None => {
                create_consumer_from_route_with_policy(
                    name,
                    input,
                    source_metadata_required,
                    no_resume,
                )
                .await?
            }
        };
        let middlewares = crate::route::resolve_output(base_output, name)?.middlewares;
        let has = |matches: fn(&Middleware) -> bool| middlewares.iter().any(matches);
        let custom_says =
            |says: fn(&dyn crate::traits::CustomMiddlewareFactory, &serde_json::Value) -> bool| {
                middlewares.iter().any(|m| match m {
                    Middleware::Custom { name, config } => {
                        crate::extensions::custom_middleware_factory(name)
                            .is_ok_and(|factory| says(factory.as_ref(), config))
                    }
                    _ => false,
                })
            };
        let policy = OutputPolicy {
            has_retry_middleware: has(|m| matches!(m, Middleware::Retry(_)))
                || custom_says(|f, c| f.retries(c)),
            has_dlq_middleware: has(|m| matches!(m, Middleware::Dlq(_)))
                || custom_says(|f, c| f.dead_letters(c)),
            has_parallel_marker: has(|m| matches!(m, Middleware::Parallel(_))),
            commits_on_close: self.output_load_mode().is_some(),
            transient_failure_policy,
            serves_clients: crate::endpoints::delivery::serves_clients(input),
        };
        if policy.serves_clients {
            crate::command_handler::CommandPublisher::serve_clients(publisher.as_ref());
        }
        Ok(RouteParts {
            publisher,
            consumer,
            policy,
            kept_listener,
        })
    }
}
