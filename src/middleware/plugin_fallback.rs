//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Middlewares this build can't apply itself: built-in ones whose feature is off, run by the
//! `full` plugin, and `custom` ones, found by name or in an installed plugin.

#[cfg(feature = "filter")]
use super::filter;
use crate::canonical_message::MessageView;
use crate::errors::InvalidConfig;
use crate::extensions::get_middleware_factory;
use crate::models::Middleware;
use crate::traits::CustomMiddlewareFactory;
use anyhow::Result;
use std::sync::Arc;

/// One layer to apply: a middleware this build has, or a run of consecutive ones it
/// lacks, applied together by the `builtin_middleware` plugin.
pub(super) enum Step<'a> {
    One(&'a Middleware),
    Plugin(&'a [Middleware]),
}

/// A built-in middleware whose feature this build lacks; metrics and otel only work in the host.
pub(super) fn served_by_plugin(middleware: &Middleware) -> bool {
    match middleware {
        Middleware::Deduplication(_) => !cfg!(feature = "dedup"),
        Middleware::Encryption(_) => !cfg!(feature = "encryption"),
        Middleware::Compression(_) => !cfg!(feature = "compression"),
        Middleware::Aggregate(_) => !cfg!(feature = "aggregate"),
        Middleware::Filter(_) => !cfg!(feature = "filter"),
        _ => false,
    }
}

/// The middlewares in config order, each run that needs the plugin grouped into one step.
pub(super) fn steps(middlewares: &[Middleware]) -> Vec<Step<'_>> {
    let mut steps = Vec::with_capacity(middlewares.len());
    for run in middlewares.chunk_by(|a, b| served_by_plugin(a) == served_by_plugin(b)) {
        if served_by_plugin(&run[0]) {
            steps.push(Step::Plugin(run));
        } else {
            steps.extend(run.iter().map(Step::One));
        }
    }
    steps
}

/// The plugin that applies `run`, with the list as its config; the old error if none is installed.
/// The map entry is preferred for a list it can run as a batch map.
pub(super) fn plugin_fallback(
    run: &[Middleware],
    route_name: &str,
    side: &str,
) -> Result<(Arc<dyn CustomMiddlewareFactory>, serde_json::Value)> {
    #[cfg(feature = "plugin-host")]
    {
        let config = serde_json::to_value(run)?;
        if runs_as_map(run) {
            match custom_middleware_factory(BUILTIN_MAP_MIDDLEWARE_PLUGIN) {
                Ok(factory) => return Ok((factory, config)),
                Err(error) => tracing::debug!(
                    "[middleware:{route_name}] no `{BUILTIN_MAP_MIDDLEWARE_PLUGIN}` plugin, trying `{BUILTIN_MIDDLEWARE_PLUGIN}`: {error:#}"
                ),
            }
        }
        match custom_middleware_factory(BUILTIN_MIDDLEWARE_PLUGIN) {
            Ok(factory) => return Ok((factory, config)),
            Err(error) => tracing::warn!(
                "[middleware:{route_name}] no `{BUILTIN_MIDDLEWARE_PLUGIN}` plugin available: {error:#}"
            ),
        }
    }
    Err(InvalidConfig(anyhow::anyhow!(
        "[middleware:{route_name}] Unsupported {side} middleware: {}",
        missing_feature(&run[0])
    ))
    .into())
}

/// The middleware name under which the `full` plugin applies a list of built-in middlewares.
pub const BUILTIN_MIDDLEWARE_PLUGIN: &str = "builtin_middleware";

/// A middleware list made only of `filter`s, evaluated on messages the caller borrows.
#[doc(hidden)]
pub struct Filters {
    #[cfg(feature = "filter")]
    predicates: Vec<filter::Predicate>,
}

impl Filters {
    /// `None` unless every entry is a `filter` this build can run.
    pub fn from_list(list: &[Middleware]) -> anyhow::Result<Option<Self>> {
        #[cfg(feature = "filter")]
        {
            let mut predicates = Vec::with_capacity(list.len());
            for middleware in list {
                let Middleware::Filter(config) = middleware else {
                    return Ok(None);
                };
                predicates.push(filter::Predicate::new(config)?);
            }
            Ok((!predicates.is_empty()).then_some(Self { predicates }))
        }
        #[cfg(not(feature = "filter"))]
        {
            let _ = list;
            Ok(None)
        }
    }

    /// Whether the message passes every filter.
    pub fn matches(&self, message: &impl MessageView) -> anyhow::Result<bool> {
        #[cfg(feature = "filter")]
        for predicate in &self.predicates {
            if !predicate.matches(message)? {
                return Ok(false);
            }
        }
        let _ = message;
        Ok(true)
    }
}

/// Like [`BUILTIN_MIDDLEWARE_PLUGIN`], for a list that only rewrites or drops messages; one
/// plugin call per batch instead of several per endpoint call.
pub const BUILTIN_MAP_MIDDLEWARE_PLUGIN: &str = "builtin_map_middleware";

/// True if [`BUILTIN_MAP_MIDDLEWARE_PLUGIN`] can run the list: deduplication and aggregate
/// act on the source's commit, which a batch map does not see.
#[doc(hidden)]
pub fn runs_as_map(list: &[Middleware]) -> bool {
    !list.iter().any(|middleware| {
        matches!(
            middleware,
            Middleware::Deduplication(_) | Middleware::Aggregate(_)
        )
    })
}

/// Says which Cargo feature a middleware this build cannot apply needs.
#[allow(dead_code)]
pub(super) fn missing_feature(middleware: &Middleware) -> String {
    let (name, feature) = match middleware {
        Middleware::Deduplication(_) => ("deduplication", "dedup"),
        Middleware::Metrics(_) => ("metrics", "metrics"),
        Middleware::Aggregate(_) => ("aggregate", "aggregate"),
        Middleware::Encryption(_) => ("encryption", "encryption"),
        Middleware::Compression(_) => ("compression", "compression"),
        Middleware::Filter(_) => ("filter", "filter"),
        _ => return "not available in this build".to_string(),
    };
    format!("`{name}` needs the `{feature}` Cargo feature, which this build does not include")
}

/// Resolves a `custom` middleware name, loading an installed plugin that
/// provides it when no factory is registered under the name yet.
pub(super) fn custom_middleware_factory(name: &str) -> Result<Arc<dyn CustomMiddlewareFactory>> {
    if let Some(factory) = get_middleware_factory(name) {
        return Ok(factory);
    }
    #[cfg(feature = "plugin-host")]
    {
        crate::plugin::discover_middleware_plugin_or_scan(name)?;
        if let Some(factory) = get_middleware_factory(name) {
            return Ok(factory);
        }
    }
    #[cfg(feature = "plugin-host")]
    let hint = format!(": {}", crate::plugin::search_path_hint(name));
    #[cfg(not(feature = "plugin-host"))]
    let hint = String::new();
    Err(anyhow::anyhow!(
        "Custom middleware factory '{name}' not found{hint}"
    ))
}
