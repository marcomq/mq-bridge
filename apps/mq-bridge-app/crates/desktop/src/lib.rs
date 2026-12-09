mod bridge;
mod key_store;
mod storage;

use anyhow::Context;
use key_store::{
    DESKTOP_SECRET_SERVICE, DesktopKeyringSecretStore, desktop_secret_metadata_path,
    load_desktop_secrets,
};
use metrics_exporter_prometheus::PrometheusBuilder;
use mq_bridge_app::config::{AppConfig, ConfigSecurityMode};
use mq_bridge_app::encrypted_config::has_config_master_key;
use mq_bridge_app::status_registry::InstanceKind;
use mq_bridge_app::ui_app::{UiApp, UiAppRuntimeHooks};
use std::sync::Arc;
use storage::{
    load_desktop_config_with_recovery, prepare_desktop_encryption_for_mode,
    reset_desktop_config_with_backup, resolve_desktop_storage_security,
};
use tauri::Manager;
use tracing::warn;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::FmtSpan;

#[derive(Clone)]
struct DesktopState {
    app: UiApp,
}

impl Drop for DesktopState {
    fn drop(&mut self) {
        self.app.remove_status_registry_lease();
    }
}

fn init_logging(config: &AppConfig) {
    let env_filter = EnvFilter::try_from_default_env()
        // The AMQP client logs each returned message with its whole payload at `warn`.
        .unwrap_or_else(|_| {
            EnvFilter::new(format!(
                "{},lapin::returned_messages=error",
                config.log_level
            ))
        });

    let logger = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_span_events(FmtSpan::CLOSE)
        .with_target(true);
    match config.logger.as_str() {
        "json" => {
            logger.json().init();
        }
        _ => {
            logger.init();
        }
    }
}

async fn shutdown_routes() {
    mq_bridge_app::mq_bridge::shutdown::stop_all_routes().await;
}

fn desktop_config_path<R: tauri::Runtime>(
    app: &tauri::App<R>,
) -> anyhow::Result<std::path::PathBuf> {
    let config_dir = app
        .path()
        .app_config_dir()
        .context("Failed to resolve desktop app config directory")?;
    std::fs::create_dir_all(&config_dir).with_context(|| {
        format!(
            "Failed to create config directory '{}'",
            config_dir.display()
        )
    })?;
    Ok(config_dir.join("config.yml"))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(feature = "rustls-aws-lc")]
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    mq_bridge_app::mq_bridge::plugin::enable_plugin_discovery();
    mq_bridge_app::open_files::raise_open_file_limit();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let config_path = desktop_config_path(app)?;
            let metadata_path = desktop_secret_metadata_path(&config_path);
            let secret_store = Arc::new(DesktopKeyringSecretStore::new(
                DESKTOP_SECRET_SERVICE,
                metadata_path.clone(),
            ));
            load_desktop_secrets(&metadata_path, DESKTOP_SECRET_SERVICE)
                .context("Failed to hydrate desktop config secrets from keyring")?;
            let (config, config_file_path, config_recovery) =
                load_desktop_config_with_recovery(&config_path, DESKTOP_SECRET_SERVICE)?;
            if matches!(
                config.security_mode(),
                ConfigSecurityMode::Sensitive | ConfigSecurityMode::Durable
            ) && !has_config_master_key()
            {
                prepare_desktop_encryption_for_mode(&config, &config_path, DESKTOP_SECRET_SERVICE)?;
            }
            let storage_security =
                resolve_desktop_storage_security(&config, &config_path, DESKTOP_SECRET_SERVICE);

            init_logging(&config);

            let builder = PrometheusBuilder::new();
            let recorder = builder.build_recorder();
            let prometheus_handle = recorder.handle();
            metrics::set_global_recorder(recorder)
                .context("Failed to install Prometheus recorder")?;

            // `metrics-exporter-prometheus` only drains its histogram buckets
            // during upkeep, and `build_recorder()` does not spawn an upkeep
            // task. Without this, the per-message
            // `queue_message_processing_duration_seconds` samples recorded by
            // mq-bridge accumulate in an unbounded AtomicBucket and slowly leak
            // memory. Drive upkeep on a timer.
            let upkeep_handle = prometheus_handle.clone();
            tauri::async_runtime::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
                loop {
                    interval.tick().await;
                    upkeep_handle.run_upkeep();
                }
            });

            metrics::describe_gauge!(
                "mq_bridge_app_info",
                "Information about the mq-bridge-app application"
            );
            metrics::gauge!("mq_bridge_app_info", "version" => env!("CARGO_PKG_VERSION")).set(1.0);

            // Plugin endpoints must be registered before the configured routes
            // are deployed, or a route naming one fails to start. `UiApp` loads
            // the same list again below, which is a no-op for an already loaded
            // library.
            mq_bridge_app::plugins::load_trusted_plugins(&config.plugins, &config.env_vars)
                .context("Failed to load configured plugins")?;

            let storage_config_path = config_path.clone();
            let storage_service = DESKTOP_SECRET_SERVICE.to_string();
            let storage_security_resolver = Arc::new(move |config: &AppConfig| {
                resolve_desktop_storage_security(config, &storage_config_path, &storage_service)
            });
            let prepare_config_path = config_path.clone();
            let prepare_service = DESKTOP_SECRET_SERVICE.to_string();
            let storage_save_prepare = Arc::new(move |config: &AppConfig| {
                prepare_desktop_encryption_for_mode(config, &prepare_config_path, &prepare_service)
            });
            let recovery_config_path = config_path.clone();
            let recovery_secret_store = secret_store.clone();
            let config_recovery_reset = Arc::new(move |config: &AppConfig| {
                reset_desktop_config_with_backup(
                    &recovery_config_path,
                    config,
                    recovery_secret_store.as_ref(),
                )
            });

            let ui_app = UiApp::new_with_secret_store_and_runtime_hooks(
                config,
                prometheus_handle,
                config_file_path,
                secret_store,
                storage_security,
                UiAppRuntimeHooks::default()
                    .with_storage_security_resolver(storage_security_resolver)
                    .with_storage_save_prepare(storage_save_prepare)
                    .with_instance_kind(InstanceKind::Tauri)
                    .with_config_recovery(config_recovery)
                    .with_config_recovery_reset(Some(config_recovery_reset)),
            )?;
            // `setup` runs outside any runtime context, so enter Tauri's before
            // spawning the heartbeat task.
            tauri::async_runtime::block_on(async { ui_app.spawn_status_registry_publisher() });

            app.manage(DesktopState { app: ui_app });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![bridge::execute_ui_request])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                window
                    .state::<DesktopState>()
                    .app
                    .remove_status_registry_lease();
                tauri::async_runtime::spawn(async {
                    shutdown_routes().await;
                });
            }
        })
        .run(tauri::generate_context!())
        .unwrap_or_else(|error| {
            warn!("error while running tauri application: {error}");
            panic!("error while running tauri application: {error}");
        });
}
