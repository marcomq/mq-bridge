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
    anyhow::ensure!(
        route.options.required_delivery.is_none(),
        "[route:{name}] required_delivery needs the `config` feature to derive the delivery guarantee"
    );
    Ok(false)
}

/// There are no callers without `config`.
pub(super) fn forget_caller(_: &str) {}

pub(super) fn is_auth_failure(_: &anyhow::Error) -> bool {
    false
}

pub(super) fn check_load_mode(_: &Route, _: &str) -> anyhow::Result<()> {
    Ok(())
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
    };
    parts.run(name, &route.options, signals).await
}
