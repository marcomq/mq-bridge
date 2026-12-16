use crate::config::{
    AppConfig, ConfigSecurityMode, ConsumerConfig, ConsumerMessageCaptureConfig,
    ConsumerOutputConfig, ConsumerResponseConfig, EnvFileSecretStore, PublisherClient, SecretStore,
};
use crate::encrypted_config::has_config_master_key;
use crate::route_metrics::{CAPTURE_SOURCE_KEY, CAPTURE_TIME_KEY, MessageCapture, RouteMetrics};
use crate::status_registry::{
    InstanceKind, InstanceStatus, LocalStatusRegistry, StatusEntity, StatusLease, StatusRoute,
    StatusSnapshot, StatusSummary, endpoint_type_label, list_off_thread,
};
use anyhow::{Result, anyhow};
use metrics_exporter_prometheus::PrometheusHandle;
use mq_bridge::models::{Endpoint, EndpointType, Route, StaticConfig};
use mq_bridge::route::{RouteHandle, RouteOutcome};
use mq_bridge::{
    CanonicalMessage, Handled, HandlerError, Passthrough, Publisher, Sent, msg, register_endpoint,
    unregister_endpoint, unregister_publisher,
};
use schemars::JsonSchema;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;

mod api;
mod consumers;
mod http;
mod status;
mod storage_security;
#[cfg(test)]
mod tests;

pub use api::*;
use consumers::*;
pub use consumers::{collector_consumer_key, collector_route_name, consumer_runtime_key};
use http::*;
pub use http::{UI_ALLOWED_HOSTS_ENV, ui_security_headers};
use storage_security::*;
pub use storage_security::{ephemeral_message_key, storage_security_for_cli};

type StorageSecurityResolver =
    dyn Fn(&AppConfig) -> StorageSecurityInfoResponse + Send + Sync + 'static;
type StorageSavePrepare = dyn Fn(&AppConfig) -> anyhow::Result<()> + Send + Sync + 'static;
type ConfigRecoveryReset =
    dyn Fn(&AppConfig) -> anyhow::Result<ConfigRecoveryResetResponse> + Send + Sync + 'static;

#[derive(Default)]
pub struct UiAppRuntimeHooks {
    storage_security_resolver: Option<Arc<StorageSecurityResolver>>,
    storage_save_prepare: Option<Arc<StorageSavePrepare>>,
    config_recovery: Option<ConfigRecoveryStatusResponse>,
    config_recovery_reset: Option<Arc<ConfigRecoveryReset>>,
    instance_kind: InstanceKind,
}

impl UiAppRuntimeHooks {
    pub fn for_cli() -> Self {
        Self {
            storage_security_resolver: Some(Arc::new(storage_security_for_cli)),
            instance_kind: InstanceKind::Cli,
            ..Self::default()
        }
    }

    pub fn with_storage_security_resolver(
        mut self,
        resolver: Arc<StorageSecurityResolver>,
    ) -> Self {
        self.storage_security_resolver = Some(resolver);
        self
    }

    pub fn with_storage_save_prepare(mut self, prepare: Arc<StorageSavePrepare>) -> Self {
        self.storage_save_prepare = Some(prepare);
        self
    }

    pub fn with_config_recovery(mut self, recovery: Option<ConfigRecoveryStatusResponse>) -> Self {
        self.config_recovery = recovery;
        self
    }

    pub fn with_config_recovery_reset(mut self, reset: Option<Arc<ConfigRecoveryReset>>) -> Self {
        self.config_recovery_reset = reset;
        self
    }

    pub fn with_instance_kind(mut self, kind: InstanceKind) -> Self {
        self.instance_kind = kind;
        self
    }
}

#[derive(Clone)]
pub struct UiApp {
    config: Arc<RwLock<AppConfig>>,
    trusted_plugin_paths: Arc<HashSet<PathBuf>>,
    metrics_handle: Option<PrometheusHandle>,
    config_file_path: Arc<String>,
    secret_store: Arc<dyn SecretStore>,
    ui_handles: Arc<RwLock<HashMap<String, RouteHandle>>>,
    /// Per-consumer message counters and their smoothed throughput. Shared with
    /// the MCP server via [`crate::route_metrics`] so both report the same rate.
    metrics: RouteMetrics,
    /// `None` when no private per-user runtime directory exists. Presence
    /// reporting is best-effort: the UI runs unchanged without it.
    status_registry: Option<Arc<LocalStatusRegistry>>,
    instance_kind: InstanceKind,
    status_lease: Arc<StdRwLock<Option<StatusLease>>>,
    storage_security: Arc<StdRwLock<StorageSecurityInfoResponse>>,
    storage_security_resolver: Option<Arc<StorageSecurityResolver>>,
    storage_save_prepare: Option<Arc<StorageSavePrepare>>,
    config_recovery: Arc<StdRwLock<Option<ConfigRecoveryStatusResponse>>>,
    config_recovery_reset: Option<Arc<ConfigRecoveryReset>>,
    /// The last `/runtime-status` result and when it was produced. Building one
    /// probes every stopped consumer's endpoint, so the status heartbeat reuses
    /// what the UI's polling already paid for instead of reconnecting every tick.
    runtime_status_cache: Arc<StdRwLock<Option<(Instant, RuntimeStatusResponse)>>>,
    /// Held across a whole `/config` update, so publisher refs and the saved config change together.
    config_update_lock: Arc<Mutex<()>>,
}

impl UiApp {
    /// Override the advertised process kind for callers using one of the
    /// compatibility constructors. Must be set before
    /// [`Self::spawn_status_registry_publisher`], which is what creates the lease.
    pub fn with_instance_kind(mut self, kind: InstanceKind) -> Self {
        self.instance_kind = kind;
        self
    }

    pub fn new(
        initial_config: AppConfig,
        metrics_handle: PrometheusHandle,
        config_file_path: String,
    ) -> Result<Self> {
        let storage_security = storage_security_for_cli(&initial_config);
        Self::new_internal(
            initial_config,
            Some(metrics_handle),
            config_file_path,
            Arc::new(EnvFileSecretStore::new(".env")),
            storage_security,
            UiAppRuntimeHooks::for_cli(),
            &[],
        )
    }

    pub fn new_with_startup_plugins(
        initial_config: AppConfig,
        metrics_handle: impl Into<Option<PrometheusHandle>>,
        config_file_path: String,
        startup_plugins: &[String],
    ) -> Result<Self> {
        let storage_security = storage_security_for_cli(&initial_config);
        Self::new_internal(
            initial_config,
            metrics_handle.into(),
            config_file_path,
            Arc::new(EnvFileSecretStore::new(".env")),
            storage_security,
            UiAppRuntimeHooks::for_cli(),
            startup_plugins,
        )
    }

    pub fn new_with_secret_store(
        initial_config: AppConfig,
        metrics_handle: PrometheusHandle,
        config_file_path: String,
        secret_store: Arc<dyn SecretStore>,
    ) -> Result<Self> {
        Self::new_internal(
            initial_config.clone(),
            Some(metrics_handle),
            config_file_path,
            secret_store,
            storage_security_for_cli(&initial_config),
            UiAppRuntimeHooks::for_cli(),
            &[],
        )
    }

    pub fn new_with_secret_store_and_storage_security(
        initial_config: AppConfig,
        metrics_handle: PrometheusHandle,
        config_file_path: String,
        secret_store: Arc<dyn SecretStore>,
        storage_security: StorageSecurityInfoResponse,
    ) -> Result<Self> {
        Self::new_internal(
            initial_config,
            Some(metrics_handle),
            config_file_path,
            secret_store,
            storage_security,
            UiAppRuntimeHooks::default(),
            &[],
        )
    }

    pub fn new_with_secret_store_and_storage_hooks(
        initial_config: AppConfig,
        metrics_handle: PrometheusHandle,
        config_file_path: String,
        secret_store: Arc<dyn SecretStore>,
        storage_security: StorageSecurityInfoResponse,
        storage_security_resolver: Arc<StorageSecurityResolver>,
        storage_save_prepare: Arc<StorageSavePrepare>,
    ) -> Result<Self> {
        Self::new_internal(
            initial_config,
            Some(metrics_handle),
            config_file_path,
            secret_store,
            storage_security,
            UiAppRuntimeHooks::default()
                .with_storage_security_resolver(storage_security_resolver)
                .with_storage_save_prepare(storage_save_prepare),
            &[],
        )
    }

    pub fn new_with_secret_store_and_runtime_hooks(
        initial_config: AppConfig,
        metrics_handle: PrometheusHandle,
        config_file_path: String,
        secret_store: Arc<dyn SecretStore>,
        storage_security: StorageSecurityInfoResponse,
        runtime_hooks: UiAppRuntimeHooks,
    ) -> Result<Self> {
        Self::new_internal(
            initial_config,
            Some(metrics_handle),
            config_file_path,
            secret_store,
            storage_security,
            runtime_hooks,
            &[],
        )
    }

    fn new_internal(
        mut initial_config: AppConfig,
        metrics_handle: Option<PrometheusHandle>,
        config_file_path: String,
        secret_store: Arc<dyn SecretStore>,
        storage_security: StorageSecurityInfoResponse,
        runtime_hooks: UiAppRuntimeHooks,
        startup_plugins: &[String],
    ) -> Result<Self> {
        initial_config.migrate_legacy_security_mode();
        let mut trusted_plugin_paths = crate::plugins::load_trusted_plugins(
            &initial_config.plugins,
            &initial_config.env_vars,
        )?
        .into_iter()
        .map(|plugin| plugin.path)
        .collect::<HashSet<_>>();
        trusted_plugin_paths.extend(
            crate::plugins::load_trusted_plugins(startup_plugins, &initial_config.env_vars)?
                .into_iter()
                .map(|plugin| plugin.path),
        );
        initial_config
            .plugins
            .extend(startup_plugins.iter().cloned());
        register_publisher_refs(&[], &initial_config.publishers);
        let app = Self {
            config: Arc::new(RwLock::new(initial_config)),
            trusted_plugin_paths: Arc::new(trusted_plugin_paths),
            metrics_handle,
            config_file_path: Arc::new(config_file_path.clone()),
            secret_store,
            ui_handles: Arc::new(RwLock::new(HashMap::new())),
            metrics: RouteMetrics::new(),
            status_registry: LocalStatusRegistry::new()
                .inspect_err(|error| tracing::debug!("local status registry unavailable: {error}"))
                .ok()
                .map(Arc::new),
            instance_kind: runtime_hooks.instance_kind,
            status_lease: Arc::new(StdRwLock::new(None)),
            storage_security: Arc::new(StdRwLock::new(storage_security)),
            storage_security_resolver: runtime_hooks.storage_security_resolver,
            storage_save_prepare: runtime_hooks.storage_save_prepare,
            config_recovery: Arc::new(StdRwLock::new(runtime_hooks.config_recovery)),
            config_recovery_reset: runtime_hooks.config_recovery_reset,
            runtime_status_cache: Arc::new(StdRwLock::new(None)),
            config_update_lock: Arc::new(Mutex::new(())),
        };

        app.ensure_throughput_updater();

        Ok(app)
    }

    /// Spawns a background task to periodically update throughput metrics for all active consumers if not already started.
    fn ensure_throughput_updater(&self) {
        self.metrics.ensure_updater();
    }

    pub async fn get_config(&self) -> AppConfig {
        let mut config = self.config.read().await.clone();
        config.migrate_legacy_security_mode();
        config
    }

    pub fn storage_security(&self) -> StorageSecurityInfoResponse {
        self.storage_security
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn config_recovery(&self) -> Option<ConfigRecoveryStatusResponse> {
        self.config_recovery
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn config_file_path(&self) -> &str {
        self.config_file_path.as_str()
    }

    pub async fn handle_ui_message(
        &self,
        msg: CanonicalMessage,
        serve_static_assets: bool,
    ) -> Result<Handled, HandlerError> {
        self.ensure_throughput_updater();

        let method = msg
            .get_metadata("http_method")
            .unwrap_or("GET")
            .to_uppercase();
        let raw_path = msg.get_metadata("http_path").unwrap_or("/");

        // Strip anything after '#' to allow the UI to send "visible identifiers"
        // that appear in the browser network tab but are ignored for routing.
        let routing_path = raw_path.split('#').next().unwrap_or("/").to_lowercase();
        // Use the original case for parameters if needed, but lowercase for routing
        let path = routing_path.as_str();

        // Only a loopback bind can tell: on any other address the name is the operator's.
        if request_peer_is_loopback(&msg) && !is_local_host_header(&msg) {
            return Ok(Handled::Publish(
                msg!("Forbidden: unexpected Host header")
                    .with_status_code("403")
                    .with_content_type("text/plain; charset=utf-8"),
            ));
        }

        if method == "POST"
            && matches!(
                path,
                "/config"
                    | "/config-recovery/reset"
                    | "/publish"
                    | "/consumer-start"
                    | "/consumer-stop"
            )
            && !is_same_origin_request(&msg)
        {
            return Ok(Handled::Publish(
                msg!("Forbidden")
                    .with_status_code("403")
                    .with_content_type("text/plain; charset=utf-8"),
            ));
        }

        let result = match (method.as_str(), path) {
            ("GET", "/health") => Ok(Handled::Publish(msg!("OK"))),
            ("GET", "/schema.json") => {
                if let Err(error) =
                    tokio::task::spawn_blocking(crate::plugins::discover_installed_plugins).await
                {
                    tracing::warn!(%error, "plugin scan for the UI schema failed");
                }
                let schema = crate::config::app_config_schema();
                self.ok_json(&schema, false)
            }
            ("GET", "/config") => {
                let config = self.get_config().await;
                if config.masks_secrets() {
                    self.ok_json(&config.masked(), false)
                } else {
                    self.ok_json(&config, false)
                }
            }
            ("GET", "/config-export") => {
                let (config, secrets) = self.get_config().await.without_secrets();
                self.ok_json(
                    &serde_json::json!({ "config": config, "secrets": secrets }),
                    true,
                )
            }
            ("GET", "/config-recovery") => self.ok_json(&self.config_recovery(), true),
            ("GET", "/storage-security") => self.ok_json(&self.storage_security(), true),
            ("GET", "/features") => self.ok_json(&FeatureAvailabilityResponse::detect(), true),
            ("GET", "/consumer-status") => {
                let consumer_key = consumer_param(&msg).unwrap_or_default();
                match self.consumer_status(&consumer_key).await {
                    Some(status) => self.ok_json(&status, false),
                    None => self.err_response(404, format!("Consumer not found: {consumer_key}")),
                }
            }
            ("POST", "/consumer-start") => {
                let consumer_key = consumer_param(&msg).unwrap_or_default();
                match self.start_consumer(&consumer_key).await {
                    Ok(true) => Ok(Handled::Publish(msg!("Started"))),
                    Ok(false) => {
                        self.err_response(404, format!("Consumer not found: {consumer_key}"))
                    }
                    Err(e) => self.err_response(500, e.to_string()),
                }
            }
            ("POST", "/consumer-stop") => {
                let consumer_key = consumer_param(&msg).unwrap_or_default();
                self.stop_consumer(&consumer_key).await;
                Ok(Handled::Publish(msg!("Stopped")))
            }
            ("GET", "/messages") => {
                let consumer = consumer_param(&msg);
                self.ok_json(&self.get_messages(consumer.as_deref()).await, true)
            }
            ("POST", "/config") => self.handle_update_config_message(msg).await,
            ("POST", "/config-recovery/reset") => self.handle_reset_config_recovery().await,
            ("POST", "/publish") => self.handle_publish_message(msg).await,
            ("GET", "/runtime-status") => self.ok_json(&self.runtime_status().await, true),
            ("GET", "/peer-status") => {
                if !request_peer_is_loopback(&msg) {
                    self.err_response(403, "Peer status is available only to loopback clients")
                } else {
                    self.ok_json(&self.peer_status().await, true)
                }
            }
            ("GET", "/metrics") => Ok(Handled::Publish(
                CanonicalMessage::from(self.render_metrics())
                    .with_content_type("text/plain; version=0.0.4"),
            )),
            ("GET", _) if serve_static_assets => self.handle_static_asset(raw_path),
            _ => Ok(Handled::Publish(msg!("Not Found").with_status_code("404"))),
        };

        let response = match result {
            Ok(Handled::Ack) => msg!("OK"),
            Ok(Handled::Publish(response)) => response,
            Err(e) => msg!(format!("Internal Server Error: {e}")).with_status_code("500"),
        };
        if response.has_metadata("http_status_code") {
            Ok(Handled::Publish(response))
        } else {
            Ok(Handled::Publish(response.with_status_code("200")))
        }
    }

    fn ok_json<T: serde::Serialize>(
        &self,
        value: &T,
        no_cache: bool,
    ) -> Result<Handled, HandlerError> {
        let mut m = CanonicalMessage::from_type(value)
            .map_err(|e| HandlerError::NonRetryable(e.into()))?
            .with_content_type("application/json");
        if no_cache {
            m = m.with_metadata_kv("Cache-Control", "no-cache, no-store, must-revalidate");
        }
        Ok(Handled::Publish(m))
    }

    fn err_response(
        &self,
        status: u16,
        message: impl Into<String>,
    ) -> Result<Handled, HandlerError> {
        let body = serde_json::json!({ "error": message.into() });
        Ok(Handled::Publish(
            msg!(body.to_string())
                .with_content_type("application/json")
                .with_status_code(status.to_string()),
        ))
    }

    pub async fn publish(&self, request: PublishRequest) -> Result<Option<PublishResponse>> {
        let PublishRequest {
            name,
            publisher_id,
            payload,
            metadata,
            endpoint,
        } = request;
        let publisher_lookup_key = publisher_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .or_else(|| {
                let trimmed_name = name.trim();
                (!trimmed_name.is_empty()).then(|| trimmed_name.to_string())
            });
        let endpoint = match endpoint {
            Some(endpoint) => endpoint,
            None => {
                let config = self.config.read().await;
                let found = config.publishers.iter().find(|publisher| {
                    publisher_lookup_key
                        .as_ref()
                        .is_some_and(|lookup| publisher.id == *lookup || publisher.name == *lookup)
                });
                let Some(publisher) = found else {
                    return Ok(None);
                };
                publisher.endpoint.clone()
            }
        };

        let trimmed_name = name.trim();
        if !trimmed_name.is_empty() {
            unregister_publisher(trimmed_name);
        }
        let publisher =
            match tokio::time::timeout(Duration::from_secs(5), Publisher::new(endpoint)).await {
                Ok(Ok(publisher)) => publisher,
                Ok(Err(e)) => return Err(anyhow!("Failed to initialize publisher: {e}")),
                Err(_) => return Err(anyhow!("Publisher initialization timed out after 5s")),
            };

        let mut canonical = CanonicalMessage::from(payload);
        for (k, v) in metadata {
            canonical.set_metadata(k, v);
        }

        let response = match publisher.send(canonical).await {
            Ok(Sent::Ack) => PublishResponse {
                status: "Ack".to_string(),
                payload: None,
                metadata: None,
            },
            Ok(Sent::Response(message)) => PublishResponse {
                status: "Response".to_string(),
                payload: Some(message.get_payload_str().to_string()),
                metadata: Some(
                    message
                        .metadata_iter()
                        .map(|(key, value)| (key.to_owned(), value.to_owned()))
                        .collect(),
                ),
            },
            Err(e) => return Err(anyhow!("Publish error: {e}")),
        };
        Ok(Some(response))
    }

    async fn handle_reset_config_recovery(&self) -> Result<Handled, HandlerError> {
        let Some(reset_hook) = self.config_recovery_reset.as_ref() else {
            return self.err_response(404, "Config recovery reset is not available");
        };
        if self.config_recovery().is_none() {
            return self.err_response(409, "No config recovery action is pending");
        }

        let current_config = self.get_config().await;
        let result = reset_hook(&current_config).map_err(HandlerError::NonRetryable)?;

        {
            let mut recovery = self
                .config_recovery
                .write()
                .unwrap_or_else(|error| error.into_inner());
            *recovery = None;
        }

        self.ok_json(&result, true)
    }

    pub async fn update_config(
        &self,
        mut new_config: AppConfig,
    ) -> std::result::Result<(), UpdateConfigError> {
        tracing::info!("Received new configuration via Web UI. Reloading...");
        // While recovery is pending the running config is an empty fallback, not
        // the file on disk. Saving it would overwrite the unreadable encrypted
        // config that /config-recovery/reset still has to back up.
        if self.config_recovery().is_some() {
            return Err(UpdateConfigError::Validation(
                "The stored configuration could not be decrypted and is still on disk. Reset it via /config-recovery/reset before saving a new configuration"
                    .to_string(),
            ));
        }
        let requested_plugin_paths = crate::plugins::canonical_plugin_paths(
            &new_config.plugins,
            &new_config.env_vars,
        )
        .map_err(|error| {
            UpdateConfigError::Validation(format!(
                "{error:#}. Native plugins are startup-only; edit the trusted startup configuration and restart the application to change them"
            ))
        })?;
        if requested_plugin_paths != *self.trusted_plugin_paths {
            return Err(UpdateConfigError::Validation(
                "Native plugins are startup-only; edit the trusted startup configuration and restart the application to change them"
                    .to_string(),
            ));
        }
        new_config.migrate_legacy_routes();
        new_config
            .check_unique_consumer_names()
            .map_err(|error| UpdateConfigError::Validation(error.to_string()))?;
        // A request that can never succeed: answered as invalid, before anything is stopped.
        if matches!(
            new_config.security_mode(),
            ConfigSecurityMode::Balanced | ConfigSecurityMode::EnvTemporaryMessages
        ) {
            new_config
                .check_secret_keys()
                .map_err(|error| UpdateConfigError::Validation(error.to_string()))?;
        }
        let consumers: Vec<crate::config::ConsumerConfig> = new_config
            .consumers
            .iter()
            .cloned()
            .map(|mut c| {
                c.name = c.name.trim().to_string();
                c.output = normalize_consumer_output(c.output, c.response.clone());
                c.response = consumer_output_response_compat(&c.output);
                c.message_capture = normalize_consumer_capture(c.message_capture);
                c
            })
            .collect();

        let _update_guard = self.config_update_lock.lock().await;
        self.apply_config(new_config, consumers).await
    }

    /// Refs are registered only once the config is saved, so other routes never resolve a
    /// proposed endpoint and a failed or cancelled update leaves the registry untouched.
    async fn apply_config(
        &self,
        mut new_config: AppConfig,
        consumers: Vec<crate::config::ConsumerConfig>,
    ) -> std::result::Result<(), UpdateConfigError> {
        let old_config = self.config.read().await.clone();
        let proposed_refs = publisher_ref_overrides(&old_config.publishers, &new_config.publishers);
        mq_bridge::with_endpoint_overrides(proposed_refs, || {
            validate_consumers(&consumers, &new_config.publishers)
        })?;

        if let Some(prepare) = &self.storage_save_prepare {
            prepare(&new_config).map_err(|error| {
                UpdateConfigError::Other(anyhow!("Failed to prepare encrypted storage: {error}"))
            })?;
        }

        {
            let mut handles = self.ui_handles.write().await;
            let find = |list: &[ConsumerConfig], key: &str| {
                list.iter()
                    .find(|consumer| consumer_runtime_key(consumer) == key)
                    .and_then(|consumer| serde_json::to_value(consumer).ok())
            };
            // A consumer that is gone or changed stops; an unchanged one keeps running.
            let changed: Vec<String> = handles
                .keys()
                .filter(|key| {
                    let old = find(&old_config.consumers, key);
                    old.is_none() || old != find(&consumers, key)
                })
                .cloned()
                .collect();

            for consumer_key in changed {
                if let Some(handle) = handles.remove(&consumer_key) {
                    handle.stop().await;
                    consumers::release_collector_route(&consumer_key);
                }
            }
        }

        // A consumer reading a publisher's ref leaves that ref to the publisher.
        let mut consumer_refs = Vec::new();
        for consumer in &consumers {
            let EndpointType::Ref(name) = &consumer.endpoint.endpoint_type else {
                continue;
            };
            if new_config
                .publishers
                .iter()
                .any(|publisher| publisher.name.trim() == name.trim())
            {
                continue;
            }
            let output_endpoint = match resolve_consumer_output(consumer, &new_config.publishers)? {
                ResolvedConsumerOutput::None => Endpoint::null(),
                ResolvedConsumerOutput::Response { .. } => Endpoint::new_response(),
                ResolvedConsumerOutput::Publisher { endpoint } => endpoint.as_ref().clone(),
            };
            consumer_refs.push((name.clone(), output_endpoint));
        }
        new_config.consumers = consumers.clone();

        let config_file = &*self.config_file_path;
        new_config
            .save_with_secret_store(config_file, self.secret_store.as_ref())
            .map_err(|e| {
                tracing::error!("Failed to save config to '{}': {}", config_file, e);
                UpdateConfigError::Other(anyhow!("Failed to save configuration: {e}"))
            })?;
        tracing::info!("Configuration saved to {}", config_file);

        if let Some(resolver) = &self.storage_security_resolver {
            let mut storage_security = self
                .storage_security
                .write()
                .unwrap_or_else(|error| error.into_inner());
            *storage_security = resolver(&new_config);
        }

        {
            let mut config_guard = self.config.write().await;
            register_publisher_refs(&config_guard.publishers, &new_config.publishers);
            for (name, endpoint) in consumer_refs {
                register_endpoint(&name, endpoint);
            }
            *config_guard = new_config;
        }

        Ok(())
    }

    async fn handle_publish_message(&self, msg: CanonicalMessage) -> Result<Handled, HandlerError> {
        let request: PublishRequest = match serde_json::from_slice(&msg.payload) {
            Ok(req) => req,
            Err(e) => {
                return Ok(Handled::Publish(
                    msg!(format!("Json deserialize error: {e}")).with_status_code("400"),
                ));
            }
        };

        let name = request
            .publisher_id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| request.name.clone());
        match self.publish(request).await {
            Ok(Some(response)) => self.ok_json(&response, false),
            Ok(None) => self.err_response(404, format!("Publisher not found: {name}")),
            Err(e) => self.err_response(500, e.to_string()),
        }
    }

    async fn handle_update_config_message(
        &self,
        msg: CanonicalMessage,
    ) -> Result<Handled, HandlerError> {
        let body = msg.payload;
        let parsed = serde_json::from_slice::<serde_json::Value>(&body).and_then(|written| {
            let mut config: AppConfig = serde_json::from_value(written.clone())?;
            config.apply_app_route_defaults(&written);
            Ok(config)
        });
        let new_config: AppConfig = match parsed {
            Ok(cfg) => cfg,
            Err(e) => {
                let mut msg_str = format!("Json deserialize error: {}", e);
                if e.line() == 1 {
                    let col = e.column();
                    let idx = col.saturating_sub(1);
                    let len = body.len();
                    let start = idx.saturating_sub(30);
                    let end = (idx + 30).min(len);
                    let snippet = String::from_utf8_lossy(&body[start..end]);
                    msg_str.push_str(&format!("\nAt: ...{}...", snippet));
                }
                tracing::error!("{}", msg_str);
                return Ok(Handled::Publish(
                    CanonicalMessage::from(msg_str).with_status_code("400"),
                ));
            }
        };

        let mut new_config = new_config;
        if let Err(error) = new_config.restore_masked(&*self.config.read().await) {
            return Ok(Handled::Publish(
                CanonicalMessage::from(error).with_status_code("400"),
            ));
        }

        match self.update_config(new_config).await {
            Ok(()) => Ok(Handled::Publish(msg!("Configuration updated"))),
            Err(e) => {
                let status_code = match e {
                    UpdateConfigError::Other(_) => "500",
                    _ => "400",
                };
                Ok(Handled::Publish(
                    msg!(e.to_string()).with_status_code(status_code),
                ))
            }
        }
    }
}

#[derive(Debug)]
pub enum UpdateConfigError {
    Validation(String),
    UnsupportedCustomResponses(String),
    RegisterOutputEndpoint(String),
    Other(anyhow::Error),
}

impl std::fmt::Display for UpdateConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Validation(message)
            | Self::UnsupportedCustomResponses(message)
            | Self::RegisterOutputEndpoint(message) => write!(f, "{message}"),
            Self::Other(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for UpdateConfigError {}
