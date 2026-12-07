//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Process-wide state: deployed routes and named endpoints (`ref`).

use super::*;

pub(super) static ROUTE_REGISTRY: OnceLock<RwLock<HashMap<String, ActiveRoute>>> = OnceLock::new();

pub(super) static ENDPOINT_REF_REGISTRY: OnceLock<RwLock<HashMap<String, Endpoint>>> =
    OnceLock::new();

thread_local! {
    static ENDPOINT_REF_OVERLAY: std::cell::RefCell<Option<EndpointOverlay>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) type EndpointOverlay = HashMap<String, Option<Endpoint>>;

pub(super) struct ActiveRoute {
    route: Route,
    handle: RouteHandle,
    deployment: u64,
}

static NEXT_DEPLOYMENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Registers a named endpoint that can be referenced by other endpoints using `ref: "name"`.
/// This will overwrite any existing endpoint with the same name.
pub fn register_endpoint(name: &str, endpoint: Endpoint) {
    let registry = ENDPOINT_REF_REGISTRY.get_or_init(|| RwLock::new(HashMap::new()));
    let mut writer = recover_write_lock(registry, "endpoint_ref_registry");
    if writer.insert(name.to_string(), endpoint).is_some() {
        debug!("Overwriting a registered endpoint named '{}'", name);
    }
}

/// Runs `f` with `overrides` layered over the registered endpoints on the current thread only,
/// so a configuration can be checked against the refs it would register without publishing
/// them. `None` hides a registered name. Other threads keep seeing the registry unchanged.
pub fn with_endpoint_overrides<R>(overrides: EndpointOverlay, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<EndpointOverlay>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            ENDPOINT_REF_OVERLAY.with(|overlay| *overlay.borrow_mut() = previous);
        }
    }
    let _restore = Restore(ENDPOINT_REF_OVERLAY.with(|overlay| overlay.replace(Some(overrides))));
    f()
}

/// Retrieves a registered endpoint by name.
pub fn get_endpoint(name: &str) -> Option<Endpoint> {
    let overridden = ENDPOINT_REF_OVERLAY.with(|overlay| {
        overlay
            .borrow()
            .as_ref()
            .and_then(|overlay| overlay.get(name).cloned())
    });
    if let Some(endpoint) = overridden {
        return endpoint;
    }
    let registry = ENDPOINT_REF_REGISTRY.get_or_init(|| RwLock::new(HashMap::new()));
    let reader = recover_read_lock(registry, "endpoint_ref_registry");
    reader.get(name).cloned()
}

/// Removes a named endpoint, so `ref: "name"` no longer resolves. Returns the removed endpoint.
pub fn unregister_endpoint(name: &str) -> Option<Endpoint> {
    let mut writer = recover_write_lock(ENDPOINT_REF_REGISTRY.get()?, "endpoint_ref_registry");
    writer.remove(name)
}

pub fn get_route(name: &str) -> Option<Route> {
    Route::get(name)
}

pub fn list_routes() -> Vec<String> {
    Route::list()
}

/// Returns why a deployed route terminated, or `None` while it is still running
/// (or if nothing is deployed under `name`).
///
/// [`Route::deploy`] keeps its [`RouteHandle`] private, so this is how a caller
/// that deployed by name — the language bindings, a supervisor — learns that a
/// drain-then-exit route finished on its own rather than waiting on a `stop()`
/// that never comes.
pub fn route_outcome(name: &str) -> Option<RouteOutcome> {
    let registry = ROUTE_REGISTRY.get()?;
    let map = recover_read_lock(registry, "route_registry");
    map.get(name)?.handle.outcome()
}

/// Returns the connection health of a deployed route, or `None` if nothing is
/// deployed under `name`. Pairs with [`route_outcome`]: after a
/// [`RouteOutcome::Failed`], `error` holds the cause.
pub fn route_status(name: &str) -> Option<EndpointStatus> {
    let registry = ROUTE_REGISTRY.get()?;
    let map = recover_read_lock(registry, "route_registry");
    Some(map.get(name)?.handle.status())
}

pub async fn stop_route(name: &str) -> bool {
    Route::stop(name).await
}

/// Stops every deployed route. Returns the names that were running.
pub async fn stop_all_routes() -> Vec<String> {
    let names = list_routes();
    // Together, so stuck routes do not add up their stop timeouts.
    futures::future::join_all(names.iter().map(|name| stop_route(name))).await;
    names
}

impl Route {
    /// Creates a new route with default concurrency (1) and batch size (512).
    ///
    /// # Arguments
    /// * `input` - The input/source endpoint for the route
    /// * `output` - The output/sink endpoint for the route
    pub fn new(input: Endpoint, output: Endpoint) -> Self {
        Self {
            input,
            output,
            ..Default::default()
        }
    }

    /// Retrieves a registered (and running) route by name.
    pub fn get(name: &str) -> Option<Self> {
        let registry = ROUTE_REGISTRY.get_or_init(|| RwLock::new(HashMap::new()));
        let map = recover_read_lock(registry, "route_registry");
        map.get(name).map(|active| active.route.clone())
    }

    /// Returns a list of all registered route names.
    pub fn list() -> Vec<String> {
        let registry = ROUTE_REGISTRY.get_or_init(|| RwLock::new(HashMap::new()));
        let map = recover_read_lock(registry, "route_registry");
        map.keys().cloned().collect()
    }

    /// Returns true if the input is of type ref (and the output isn't)
    pub fn is_ref(&self) -> bool {
        matches!(self.input.endpoint_type, EndpointType::Ref(_))
            && !matches!(self.output.endpoint_type, EndpointType::Ref(_))
    }

    /// Registers the route's output endpoint under the given name.
    /// This allows other routes to reference this output using `ref: "name"`.
    pub fn register_output_endpoint(&self, name: Option<&str>) -> Result<(), anyhow::Error> {
        match name {
            Some(name) => {
                register_endpoint(name, self.output.clone());
            }
            None => {
                if let EndpointType::Ref(name) = &self.input.endpoint_type {
                    register_endpoint(name, self.output.clone());
                } else {
                    return Err(anyhow::anyhow!(
                        "No name and input is not a reference endpoint"
                    ));
                }
            }
        };
        Ok(())
    }

    /// Registers the route and starts it.
    /// If a route with the same name is already running, it will be stopped first.
    ///    
    /// # Examples
    /// ```
    /// use mq_bridge::{Route, models::Endpoint};
    ///
    /// let route = Route::new(Endpoint::new_memory("in", 10), Endpoint::new_memory("out", 10));
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// route.deploy("global_route").await.unwrap();
    /// assert!(Route::get("global_route").is_some());
    /// # });
    /// ```
    pub async fn deploy(&self, name: &str) -> anyhow::Result<()> {
        self.deploy_tracked(name).await.map(|_| ())
    }

    /// [`deploy`](Self::deploy), returning an id for [`stop_deployment`](Self::stop_deployment).
    pub(super) async fn deploy_tracked(&self, name: &str) -> anyhow::Result<u64> {
        forget_caller(name);
        Self::stop(name).await;

        let handle = self.run(name).await?;
        let deployment = NEXT_DEPLOYMENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let active = ActiveRoute {
            route: self.clone(),
            handle,
            deployment,
        };

        let registry = ROUTE_REGISTRY.get_or_init(|| RwLock::new(HashMap::new()));
        let replaced = {
            let mut map = recover_write_lock(registry, "route_registry");
            map.insert(name.to_string(), active)
        };
        // A concurrent deploy of the same name may have registered in between.
        if let Some(replaced) = replaced {
            Self::stop_active(replaced).await;
        }
        Ok(deployment)
    }

    /// Stops `name` only if it is still this deployment, not a later one under the same name.
    pub(super) async fn stop_deployment(name: &str, deployment: u64) -> bool {
        let registry = ROUTE_REGISTRY.get_or_init(|| RwLock::new(HashMap::new()));
        let active = {
            let mut map = recover_write_lock(registry, "route_registry");
            match map.get(name) {
                Some(active) if active.deployment == deployment => map.remove(name),
                _ => None,
            }
        };
        match active {
            Some(active) => {
                Self::stop_active(active).await;
                true
            }
            None => false,
        }
    }

    /// Stops a running route by name and removes it from the registry.
    /// Waits up to 5 seconds for the route task to join; if the timeout elapses
    /// the task is aborted and the implementation awaits the aborted handle to
    /// ensure the background task has fully terminated before returning.
    pub async fn stop(name: &str) -> bool {
        let registry = ROUTE_REGISTRY.get_or_init(|| RwLock::new(HashMap::new()));
        let active_opt = {
            let mut map = recover_write_lock(registry, "route_registry");
            map.remove(name)
        };

        if let Some(active) = active_opt {
            Self::stop_active(active).await;
            true
        } else {
            false
        }
    }

    pub(super) async fn stop_active(active: ActiveRoute) {
        // Move the handle out so we can operate on its internals.
        let handle = active.handle;

        // Signal the route to stop and close the shutdown channel.
        let _ = handle.shutdown_tx.send(()).await;
        handle.shutdown_tx.close();

        // Extract the JoinHandle so we can monitor and, if needed, abort it.
        let mut join_handle = handle.handle;
        tokio::select! {
            res = &mut join_handle => {
                // The task finished naturally within the 5s window
                let _ = res;
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
                // The 5s timer finished first - abort the task to ensure it doesn't linger.
                tracing::warn!(
                    "Route did not stop within 5s; aborting it. Disconnect hooks are skipped and in-flight messages are redelivered."
                );
                join_handle.abort();
                // Await the handle one last time to ensure the task has fully shut down.
                let _ = join_handle.await;
            }
        }
    }
}

/// The endpoint a `ref` names, with the `ref`'s middlewares outside the referenced ones.
pub(crate) fn resolve_endpoint(endpoint: &Endpoint, route_name: &str) -> anyhow::Result<Endpoint> {
    let mut visited = std::collections::HashSet::new();
    resolve_endpoint_recursive(endpoint, route_name, &mut visited)
}

/// Resolves an output like [`resolve_endpoint`], except that a `ref` to a registered
/// publisher, with no endpoint of that name, stays a `ref`, its middlewares outside the ones
/// the publisher was built with. A publisher not built from an endpoint is refused: the route
/// could not tell whether it retries or dead-letters.
pub(crate) fn resolve_output(endpoint: &Endpoint, route_name: &str) -> anyhow::Result<Endpoint> {
    let EndpointType::Ref(name) = &endpoint.endpoint_type else {
        return resolve_endpoint(endpoint, route_name);
    };
    let publisher = match get_endpoint(name) {
        None => crate::publisher::get_publisher(name),
        Some(_) => None,
    };
    let Some(publisher) = publisher else {
        return resolve_endpoint(endpoint, route_name);
    };
    let inner = publisher.middlewares().ok_or_else(|| {
        anyhow::anyhow!(
            "[route:{route_name}] publisher '{name}' was not built from an endpoint, so the route cannot tell whether it retries or dead-letters; register its endpoint with `register_endpoint` instead"
        )
    })?;
    let mut resolved = endpoint.clone();
    resolved.middlewares.extend_from_slice(inner);
    Ok(resolved)
}

fn resolve_endpoint_recursive(
    endpoint: &Endpoint,
    route_name: &str,
    visited: &mut std::collections::HashSet<String>,
) -> anyhow::Result<Endpoint> {
    const MAX_DEPTH: usize = 16;
    if visited.len() > MAX_DEPTH {
        return Err(anyhow::anyhow!(
            "Reference recursion depth exceeded limit of {}",
            MAX_DEPTH
        ));
    }

    if let EndpointType::Ref(name) = &endpoint.endpoint_type {
        if !visited.insert(name.clone()) {
            return Err(anyhow::anyhow!(
                "[route:{}] Circular reference detected for endpoint '{}'",
                route_name,
                name
            ));
        }

        let referenced_endpoint = get_endpoint(name).ok_or_else(|| {
            anyhow::anyhow!(
                "[route:{}] Referenced endpoint '{}' not found",
                route_name,
                name
            )
        })?;

        let mut resolved = resolve_endpoint_recursive(&referenced_endpoint, route_name, visited)?;
        // Merge middlewares: The ref's middlewares should be outer (applied last in the rev() loop).
        // Since apply_middlewares_to_consumer iterates in reverse, we prepend the ref's middlewares.
        let mut new_middlewares = endpoint.middlewares.clone();
        new_middlewares.extend(resolved.middlewares);
        resolved.middlewares = new_middlewares;
        Ok(resolved)
    } else {
        Ok(endpoint.clone())
    }
}
