//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Starting a route in a build without `config`: its endpoints are `custom`, `ref` or `null`,
//! so there is no typed configuration to check and no fast path. The typed half is in
//! `config/connect.rs`.

use super::*;

pub(super) fn prepare_start(route: &Route, name: &str, _no_resume: bool) -> anyhow::Result<bool> {
    route.options.validate()?;
    check_load_mode(route, name)?;
    Ok(false)
}

/// The checks that hold for every start, `run_until_err` included.
pub(super) fn check_load_mode(route: &Route, name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        route.options.required_delivery.is_none(),
        "[route:{name}] required_delivery needs the `config` feature to derive the delivery guarantee"
    );
    if !route.options.allow_fault_injection {
        for (role, endpoint) in [("input", &route.input), ("output", &route.output)] {
            let endpoint = crate::route::resolve_output(endpoint, name)?;
            anyhow::ensure!(
                !endpoint.middlewares.iter().any(injects_faults),
                "[route:{name}] random_panic middleware is disabled by default for {role} endpoints; set allow_fault_injection: true to enable it"
            );
        }
    }
    Ok(())
}

/// An enabled `random_panic`, which the full plugin applies as a built-in middleware.
fn injects_faults(middleware: &crate::models::Middleware) -> bool {
    let crate::models::Middleware::Custom { name, config } = middleware;
    name == "random_panic" && config.get("enabled") != Some(&serde_json::Value::Bool(false))
}

/// There are no callers without `config`.
pub(super) fn forget_caller(_: &str) {}

pub(super) fn is_auth_failure(_: &anyhow::Error) -> bool {
    false
}

pub(super) async fn run_attempt(
    route: &Route,
    name: &str,
    signals: RunSignals,
    _no_resume: bool,
) -> anyhow::Result<bool> {
    let consumer = crate::models::create_consumer(name, &route.input).await?;
    let publisher = crate::models::create_publisher(name, &route.output).await?;
    let (has_retry_middleware, has_dlq_middleware) =
        crate::models::retries_and_dead_letters(name, &route.output)?;
    let parts = RouteParts {
        publisher,
        consumer,
        policy: OutputPolicy {
            has_retry_middleware,
            has_dlq_middleware,
            ..OutputPolicy::default()
        },
        kept_listener: false,
    };
    parts.run(name, &route.options, signals).await
}
