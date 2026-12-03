//! The one IPC command the UI calls. `apiFetch` in `ui/src/lib/api.ts` sends its
//! requests here on the desktop, so the UI talks to the same handlers as in a browser;
//! a plain `fetch` is not redirected.

use crate::DesktopState;
use crate::key_store::{
    DESKTOP_SECRET_SERVICE, delete_desktop_secrets_for_metadata, desktop_secret_metadata_path,
    summarize_desktop_secret_status,
};
use mq_bridge_app::mq_bridge::{CanonicalMessage, Handled};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Deserialize)]
pub(crate) struct DesktopUiRequest {
    method: String,
    path: String,
    #[serde(default)]
    query: String,
    #[serde(default)]
    body_text: String,
}

#[derive(Serialize)]
pub(crate) struct BridgeResponse {
    status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body_json: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    headers: HashMap<String, String>,
}

impl BridgeResponse {
    fn json(status: u16, body_json: serde_json::Value) -> Self {
        Self {
            status,
            content_type: Some("application/json".to_string()),
            body_text: None,
            body_json: Some(body_json),
            headers: HashMap::new(),
        }
    }
}

impl From<Handled> for BridgeResponse {
    fn from(handled: Handled) -> Self {
        let message = match handled {
            Handled::Ack => CanonicalMessage::from("OK"),
            Handled::Publish(message) => message,
        };

        let status = message
            .get_metadata("http_status_code")
            .and_then(|value: &str| value.parse::<u16>().ok())
            .unwrap_or(200);
        let content_type = message.get_metadata("Content-Type").map(str::to_owned);
        let headers = message
            .metadata_iter()
            .filter(|(key, _)| *key != "http_status_code" && *key != "Content-Type")
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();

        let body_json = content_type
            .as_deref()
            .filter(|value| value.starts_with("application/json"))
            .and_then(|_| serde_json::from_slice::<serde_json::Value>(&message.payload).ok());
        let body_text = body_json
            .is_none()
            .then(|| message.get_payload_str().to_string());

        Self {
            status,
            content_type,
            body_text,
            body_json,
            headers,
        }
    }
}

#[tauri::command]
pub(crate) async fn execute_ui_request(
    state: tauri::State<'_, DesktopState>,
    request: DesktopUiRequest,
) -> Result<BridgeResponse, String> {
    let started = Instant::now();
    let result = dispatch(&state, &request).await;
    let elapsed_ms = started.elapsed().as_millis();
    match &result {
        Ok(response) => tracing::debug!(
            method = %request.method,
            path = %request.path,
            query = %request.query,
            body_len = request.body_text.len(),
            status = response.status,
            elapsed_ms,
            "UI request"
        ),
        Err(error) => tracing::warn!(
            method = %request.method,
            path = %request.path,
            query = %request.query,
            elapsed_ms,
            "UI request failed: {error}"
        ),
    }
    result
}

async fn dispatch(
    state: &DesktopState,
    request: &DesktopUiRequest,
) -> Result<BridgeResponse, String> {
    let method = request.method.to_uppercase();
    if request.path == "/desktop-secrets" {
        return desktop_secrets(state, &method).await;
    }

    let mut message = CanonicalMessage::from(request.body_text.clone());
    message.set_metadata("http_method", method);
    message.set_metadata("http_path", request.path.clone());
    // Tauri IPC is an in-process, same-user caller and is therefore trusted as
    // the local loopback equivalent for the read-only peer registry endpoint.
    if request.path.eq_ignore_ascii_case("/peer-status") {
        message.set_metadata("mqb_peer_loopback", "true");
    }
    if !request.query.is_empty() {
        message.set_metadata("http_query", request.query.clone());
    }

    state
        .app
        .handle_ui_message(message, false)
        .await
        .map(BridgeResponse::from)
        .map_err(|e| e.to_string())
}

async fn desktop_secrets(state: &DesktopState, method: &str) -> Result<BridgeResponse, String> {
    let metadata_path = desktop_secret_metadata_path(Path::new(state.app.config_file_path()));
    match method {
        "GET" => {
            let config = state.app.get_config().await;
            let summary = summarize_desktop_secret_status(
                config.referenced_secret_keys(),
                &metadata_path,
                DESKTOP_SECRET_SERVICE,
            );
            let body = serde_json::to_value(summary).map_err(|error| error.to_string())?;
            Ok(BridgeResponse::json(200, body))
        }
        "DELETE" => {
            let deleted =
                delete_desktop_secrets_for_metadata(&metadata_path, DESKTOP_SECRET_SERVICE)
                    .map_err(|error| error.to_string())?;
            Ok(BridgeResponse::json(
                200,
                serde_json::json!({ "deleted": deleted }),
            ))
        }
        _ => Ok(BridgeResponse::json(
            405,
            serde_json::json!({ "error": format!("{method} is not allowed on /desktop-secrets") }),
        )),
    }
}
