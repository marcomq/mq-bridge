//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Checks run before a route starts: fault middleware, plugins, replay-safe sinks.

use super::*;
use crate::models::MAX_ENDPOINT_DEPTH;

pub(super) fn check_fault_middleware_allowed(
    endpoint: &Endpoint,
    route_name: &str,
    role: &str,
    depth: usize,
    visited: &mut std::collections::HashSet<String>,
) -> anyhow::Result<()> {
    if depth > MAX_ENDPOINT_DEPTH {
        return Err(anyhow::anyhow!(
            "[route:{}] Endpoint policy recursion depth exceeded limit of {}",
            route_name,
            MAX_ENDPOINT_DEPTH
        ));
    }

    if endpoint
        .middlewares
        .iter()
        .any(|m| matches!(m, Middleware::RandomPanic(cfg) if cfg.enabled))
    {
        return Err(anyhow::anyhow!(
            "[route:{}] random_panic middleware is disabled by default for {} endpoints; set allow_fault_injection: true to enable it",
            route_name,
            role
        ));
    }
    if let EndpointType::Ref(name) = &endpoint.endpoint_type {
        if visited.insert(name.clone()) {
            if let Some(referenced) = get_endpoint(name) {
                check_fault_middleware_allowed(&referenced, route_name, role, depth + 1, visited)?;
            }
        }
    }
    for endpoint in endpoint.nested() {
        check_fault_middleware_allowed(endpoint, route_name, role, depth + 1, visited)?;
    }

    Ok(())
}

pub(super) fn endpoint_tree_has_buffer(
    endpoint: &Endpoint,
    visited_refs: &mut HashSet<String>,
) -> bool {
    if endpoint
        .middlewares
        .iter()
        .any(|middleware| matches!(middleware, Middleware::Buffer(_)))
    {
        return true;
    }

    if endpoint.middlewares.iter().any(|middleware| {
        matches!(middleware, Middleware::Dlq(config) if endpoint_tree_has_buffer(&config.endpoint, visited_refs))
    }) {
        return true;
    }

    match &endpoint.endpoint_type {
        EndpointType::Ref(name) => {
            visited_refs.insert(name.clone())
                && get_endpoint(name)
                    .is_some_and(|referenced| endpoint_tree_has_buffer(&referenced, visited_refs))
        }
        EndpointType::Reader(inner) => endpoint_tree_has_buffer(inner, visited_refs),
        other => (other.output_legs().into_iter())
            .any(|endpoint| endpoint_tree_has_buffer(endpoint, visited_refs)),
    }
}

/// Loads the plugins this endpoint tree names, so route analysis sees their factories.
#[cfg(feature = "plugin-host")]
pub(super) fn load_named_plugins(
    endpoint: &Endpoint,
    depth: usize,
    visited_refs: &mut HashSet<String>,
) -> anyhow::Result<()> {
    if depth > MAX_ENDPOINT_DEPTH {
        return Ok(());
    }
    for middleware in &endpoint.middlewares {
        if let Middleware::Custom { name, .. } = middleware {
            if crate::extensions::get_middleware_factory(name).is_none() {
                crate::plugin::discover_middleware_plugin_or_scan(name)?;
            }
        }
    }
    match &endpoint.endpoint_type {
        EndpointType::Custom { name, .. }
            if crate::endpoints::named_endpoint_factory(name).is_none() =>
        {
            crate::plugin::discover_endpoint_plugin_or_scan(name)?;
        }
        EndpointType::Ref(name) if visited_refs.insert(name.clone()) => {
            if let Some(referenced) = get_endpoint(name) {
                load_named_plugins(&referenced, depth + 1, visited_refs)?;
            }
        }
        _ => {}
    }
    for endpoint in endpoint.nested() {
        load_named_plugins(endpoint, depth + 1, visited_refs)?;
    }
    Ok(())
}

/// Fails on the first `custom` endpoint or middleware in this tree that no registered
/// factory or plugin provides, with the error building it would give. A missing plugin is a
/// configuration error, so it is reported before the other side starts connecting.
pub(super) fn check_named_factories(
    endpoint: &Endpoint,
    depth: usize,
    visited_refs: &mut HashSet<String>,
) -> anyhow::Result<()> {
    if depth > MAX_ENDPOINT_DEPTH {
        return Ok(());
    }
    for middleware in &endpoint.middlewares {
        if let Middleware::Custom { name, .. } = middleware {
            crate::extensions::custom_middleware_factory(name)?;
        }
    }
    match &endpoint.endpoint_type {
        EndpointType::Custom { name, .. } => {
            crate::extensions::endpoint_factory_or_plugin(
                name,
                crate::endpoints::named_endpoint_factory(name),
            )?;
        }
        EndpointType::Ref(name) if visited_refs.insert(name.clone()) => {
            if let Some(referenced) = get_endpoint(name) {
                check_named_factories(&referenced, depth + 1, visited_refs)?;
            }
        }
        _ => {}
    }
    for endpoint in endpoint.nested() {
        check_named_factories(endpoint, depth + 1, visited_refs)?;
    }
    Ok(())
}

/// The name of the first sink in this output that replaces its target with each run's data.
pub(super) fn endpoint_tree_full_replay_sink(
    endpoint: &Endpoint,
    visited_refs: &mut HashSet<String>,
) -> Option<String> {
    match &endpoint.endpoint_type {
        EndpointType::Custom { name, config } => crate::extensions::get_endpoint_factory(name)
            .filter(|factory| factory.requires_full_replay(config))
            .map(|_| name.clone()),
        EndpointType::Ref(name) => {
            if !visited_refs.insert(name.clone()) {
                return None;
            }
            get_endpoint(name)
                .and_then(|referenced| endpoint_tree_full_replay_sink(&referenced, visited_refs))
        }
        other => (other.output_legs().into_iter())
            .find_map(|endpoint| endpoint_tree_full_replay_sink(endpoint, visited_refs)),
    }
}

/// Whether any endpoint inside this one sets `load_mode`; it is only valid as the route output
/// itself. Nowhere else does a disconnect hook commit the load, so its rows would be lost.
fn nested_load_mode_sink(endpoint: &Endpoint, visited_refs: &mut HashSet<String>) -> bool {
    let nested = |endpoint: &Endpoint, visited: &mut HashSet<String>| {
        endpoint.endpoint_type.load_mode().is_some() || nested_load_mode_sink(endpoint, visited)
    };
    if (endpoint.nested().into_iter()).any(|e| nested(e, visited_refs)) {
        return true;
    }
    match &endpoint.endpoint_type {
        EndpointType::Ref(name) => {
            visited_refs.insert(name.clone())
                && get_endpoint(name).is_some_and(|referenced| nested(&referenced, visited_refs))
        }
        _ => false,
    }
}

impl Route {
    /// The `load_mode` of an output that commits the whole drain at its end.
    pub(super) fn output_load_mode(&self) -> Option<crate::models::SqlLoadMode> {
        self.output.endpoint_type.load_mode()
    }

    pub(super) fn check_load_mode(&self, name: &str, no_resume: bool) -> anyhow::Result<()> {
        let invalid =
            |text: String| Err(crate::errors::InvalidConfig(anyhow::anyhow!(text)).into());
        if nested_load_mode_sink(&self.output, &mut HashSet::new())
            || nested_load_mode_sink(&self.input, &mut HashSet::new())
        {
            return invalid(format!(
                "Route '{name}': `load_mode` is only supported on a SQL or MongoDB endpoint that is the route \
                 output itself, not inside another endpoint (ref, fanout, switch, request, sequence, reader, an \
                 llm_agent tool) or a middleware such as dlq."
            ));
        }
        if self.input.endpoint_type.load_mode().is_some() {
            return invalid(format!(
                "Route '{name}': `load_mode` belongs on the output; the input does not use it."
            ));
        }
        if self.output_load_mode().is_none() {
            return Ok(());
        }
        if !self.options.exit_on_empty {
            return invalid(format!(
                "Route '{name}': `load_mode` commits when the route has drained its source; set \
                 `exit_on_empty: true` (or run with --drain)."
            ));
        }
        if !source_replays_from_start(&self.input, no_resume, 0) {
            return invalid(format!(
                "Route '{name}': `load_mode` rolls a failed run back completely, so the input must \
                 read the full data set again on the next run; this one resumes from a saved \
                 position, consumes what it reads, or deduplicates across runs."
            ));
        }
        Ok(())
    }

    /// Validates the route configuration, checking if endpoints are supported and correctly configured.
    /// Core types like file, memory, and response are always supported.
    /// # Arguments
    /// * `name` - The name of the route
    /// * `allowed_endpoints` - An optional list of allowed endpoint types
    pub fn check(
        &self,
        name: &str,
        allowed_endpoints: Option<&[&str]>,
    ) -> anyhow::Result<Vec<String>> {
        self.check_with_resume(name, allowed_endpoints, false)
    }

    /// Loads the plugins the route names before anything asks the factory registry.
    pub(super) fn load_named_plugins(&self) -> anyhow::Result<()> {
        #[cfg(feature = "plugin-host")]
        {
            let mut visited_refs = HashSet::new();
            load_named_plugins(&self.input, 0, &mut visited_refs)?;
            load_named_plugins(&self.output, 0, &mut visited_refs)?;
        }
        Ok(())
    }

    /// See [`check_named_factories`]; run after [`Self::load_named_plugins`].
    pub(super) fn check_named_factories(&self) -> anyhow::Result<()> {
        let mut visited_refs = HashSet::new();
        check_named_factories(&self.input, 0, &mut visited_refs)?;
        check_named_factories(&self.output, 0, &mut visited_refs)
    }

    pub(super) fn check_with_resume(
        &self,
        name: &str,
        allowed_endpoints: Option<&[&str]>,
        no_resume: bool,
    ) -> anyhow::Result<Vec<String>> {
        self.options.validate()?;
        self.load_named_plugins()
            .map_err(|error| anyhow::anyhow!("[route:{name}] {error:#}"))?;
        if !self.options.allow_fault_injection {
            check_fault_middleware_allowed(
                &self.input,
                name,
                "input",
                0,
                &mut std::collections::HashSet::new(),
            )?;
            check_fault_middleware_allowed(
                &self.output,
                name,
                "output",
                0,
                &mut std::collections::HashSet::new(),
            )?;
        }

        let mut warnings = Vec::new();
        warnings.extend(crate::endpoints::check_consumer(
            name,
            &self.input,
            allowed_endpoints,
        )?);
        warnings.extend(crate::endpoints::check_publisher(
            name,
            &self.output,
            allowed_endpoints,
        )?);
        if let Some(warning) = self.options.in_flight_warning() {
            warnings.push(format!("Route '{name}': {warning}"));
        }
        if self.options.concurrency > 1
            && (endpoint_tree_has_buffer(&self.input, &mut HashSet::new())
                || endpoint_tree_has_buffer(&self.output, &mut HashSet::new()))
        {
            warnings.push(format!(
                "Route '{name}' uses buffer middleware with concurrency {}. Buffering preserves \
                 order within each batch, but concurrent destination writes may complete out of \
                 source order. Use concurrency: 1 when destination order must be preserved.",
                self.options.concurrency
            ));
        }
        if self.options.concurrency <= 1
            && self
                .output
                .middlewares
                .iter()
                .any(|middleware| matches!(middleware, Middleware::Parallel(_)))
        {
            warnings.push(format!(
                "Route '{name}' has `parallel` on its output at concurrency 1, so the entries \
                 above it never overlap. Raise `concurrency` to run them on several batches at once."
            ));
        }
        if self
            .resolved_input()
            .is_some_and(|input| dedup_keys_on_minted_message_id(&input))
        {
            warnings.push(format!(
                "Route '{name}' deduplicates on `message_id`, which this input mints fresh on \
                 every read, so a redelivery never matches. Set the deduplication `key` to a \
                 business key, or to `%{{metadata:mqb.id}}` derived by the `id` middleware."
            ));
        }
        if let Some(required) = self.options.required_delivery {
            let actual = self.delivery_guarantee();
            if actual < required {
                return Err(anyhow::anyhow!(
                    "Route '{name}' requires {required} delivery, but its configuration supports \
                     only {actual}. Make the sink write idempotent (Mongo `id_field`, SQL `ON \
                     CONFLICT … DO NOTHING`, file/object_store `name_by: source_position`), \
                     see docs/DELIVERY.md."
                ));
            }
        }
        self.check_load_mode(name, no_resume)?;
        if let Some(sink) = endpoint_tree_full_replay_sink(&self.output, &mut HashSet::new()) {
            if !source_replays_from_start(&self.input, no_resume, 0) {
                let input = match self.resolved_input().as_ref().map(|i| &i.endpoint_type) {
                    Some(EndpointType::Custom { name, .. }) => name.clone(),
                    Some(endpoint_type) => endpoint_type.name().to_string(),
                    None => self.input.endpoint_type.name().to_string(),
                };
                return Err(anyhow::anyhow!(
                    "Route '{name}': the '{sink}' output replaces its target with the data of \
                     each run, but the '{input}' input does not read the full data set on every \
                     run: it resumes from a saved position, consumes what it reads, or \
                     deduplicates across runs. Use an input that reads everything each time, \
                     see docs/DELIVERY.md."
                ));
            }
        }
        Ok(warnings)
    }
}
