//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! HTTP APIs that take many JSON documents in one request; the input is in `consumer`.
//!
//! Search engines and similar stores differ in three things only: the body an
//! upsert carries, how documents are deleted, and how the outcome is reported.
//! All three are configuration here, so a new target is a recipe, not code.
//! Messages are sent in order: a batch is cut into runs of upserts and deletes,
//! and after a request that may be retried nothing later in the batch is sent.

mod auth;
mod consumer;
mod presets;
mod publisher;
mod query;
mod stream_query;
pub use crate::models::{
    ElasticsearchConfig, ElasticsearchMode, LlmAgentConfig, LlmAnswer, LlmHostedAgentConfig,
    LlmHostedMcpServer, LlmHostedProvider, LlmMcpServer, LlmProvider, LlmTool, MeilisearchConfig,
    OpenAiChatConfig, OpenAiEmbeddingsConfig, QdrantConfig, TypesenseConfig,
};
pub use consumer::HttpBulkConsumer;
pub(crate) use consumer::cursor_checkpoint;
pub(crate) use presets::builtin as builtin_preset;
pub use presets::{
    base_url as preset_base_url, named_endpoint, preset_names, register_preset,
    register_preset_with, schema as preset_schema, segment as preset_segment,
};
pub use publisher::HttpBulkPublisher;
pub(crate) use stream_query::StreamQueryPublisher;

use crate::models::HttpBulkConfig;
use anyhow::{Context, bail};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::time::Duration;
use tracing::warn;

const JSON: &str = "application/json";
/// Most characters of a response body quoted in an error.
const QUOTED_RESPONSE_CHARS: usize = 500;
/// Longest wait for a response byte when `request_timeout_ms` is unset.
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(300);

/// The client, base URL, headers and credentials both directions of the endpoint share.
struct Connection {
    http: reqwest::Client,
    base: String,
    headers: HeaderMap,
    auth: auth::Auth,
}

impl Connection {
    fn new(config: &HttpBulkConfig) -> anyhow::Result<Self> {
        let streams = config.read.as_ref().and_then(|read| read.stream).is_some();
        Self::build(config, streams)
    }

    /// For responses read as a stream: `request_timeout_ms` bounds each silence.
    fn streaming(config: &HttpBulkConfig) -> anyhow::Result<Self> {
        Self::build(config, true)
    }

    fn build(config: &HttpBulkConfig, streams: bool) -> anyhow::Result<Self> {
        let url = url::Url::parse(&config.url).context("Invalid http_bulk URL")?;
        if !url.has_host() || !matches!(url.scheme(), "http" | "https") {
            bail!("http_bulk URL must be an absolute http(s) URL, e.g. 'http://localhost:7700'");
        }
        if url.query().is_some() || url.fragment().is_some() {
            bail!("http_bulk URL must not carry a query or fragment; put it into the request path");
        }
        if config.tls.required && url.scheme() != "https" {
            bail!("http_bulk tls.required needs an https URL");
        }
        let mut headers = HeaderMap::new();
        for (name, value) in &crate::models::decode_header_map_keys(&config.headers) {
            headers.insert(
                HeaderName::from_bytes(name.as_bytes())
                    .with_context(|| format!("http_bulk header name '{name}' is not valid"))?,
                HeaderValue::from_str(value)
                    .with_context(|| format!("http_bulk header '{name}' has an invalid value"))?,
            );
        }
        // No redirect following: reqwest would resend custom credential headers to another host.
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            // Without a request timeout this is what ends a request to a peer that is gone.
            .tcp_keepalive(Duration::from_secs(60))
            .connect_timeout(Duration::from_millis(
                config.connect_timeout_ms.unwrap_or(10_000),
            ));
        builder = match config.request_timeout_ms {
            Some(0) => builder,
            // An open stream has no total duration: the timeout bounds each silence.
            Some(ms) if streams => builder.read_timeout(Duration::from_millis(ms)),
            Some(ms) => builder.timeout(Duration::from_millis(ms)),
            None if streams => builder,
            // A pooled connection the server stopped reading would hang without end.
            None => builder.read_timeout(DEFAULT_READ_TIMEOUT),
        };
        crate::support::tls_check::warn_unverified("http_bulk", config.tls.accept_invalid_certs);
        builder = crate::support::tls::reqwest_tls(builder, &config.tls, "http_bulk")?;
        let auth = auth::Auth::new(config.auth.as_ref(), config.tls.required)?;
        if sends_credentials_in_clear(&url, &headers, &auth) {
            warn!(
                host = url.host_str(),
                "http_bulk sends its headers and credentials unencrypted; use an https URL"
            );
        }
        Ok(Self {
            http: builder
                .build()
                .context("Failed to build http_bulk client")?,
            base: url.as_str().trim_end_matches('/').to_string(),
            headers,
            auth,
        })
    }

    /// A request to `url` with the configured headers.
    fn request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        self.http.request(method, url).headers(self.headers.clone())
    }

    /// Sends `request` authenticated; every request of the endpoint goes through here.
    async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, auth::SendError> {
        self.auth.send(&self.http, request).await
    }
}

/// Whether the URL names this machine, where clear-text credentials never leave it.
fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost",
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

fn sends_credentials_in_clear(url: &url::Url, headers: &HeaderMap, auth: &auth::Auth) -> bool {
    url.scheme() == "http"
        && !is_loopback(url)
        && (!headers.is_empty() || !matches!(auth, auth::Auth::None))
}

fn quoted(text: &str) -> String {
    match text.char_indices().nth(QUOTED_RESPONSE_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod clear_text_tests {
    use super::*;

    #[test]
    fn only_remote_http_with_headers_or_auth_sends_credentials_in_clear() {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("secret"));
        let clear = |url: &str, headers: &HeaderMap| {
            sends_credentials_in_clear(&url::Url::parse(url).unwrap(), headers, &auth::Auth::None)
        };
        assert!(clear("http://search.example:7700", &headers));
        assert!(!clear("http://search.example:7700", &HeaderMap::new()));
        assert!(!clear("https://search.example:7700", &headers));
        assert!(!clear("http://localhost:7700", &headers));
        assert!(!clear("http://127.0.0.1:7700", &headers));
        assert!(!clear("http://[::1]:7700", &headers));
    }
}

#[cfg(all(test, feature = "plugin-host", feature = "test-utils"))]
mod tests {
    use super::*;
    use serde_json::Value;

    /// The named endpoint an endpoint node holds, with its config.
    fn named(endpoint: &Value) -> Option<(&'static str, &Value)> {
        preset_names().find_map(|name| Some((name, endpoint.get(name)?)))
    }

    /// Builds the publisher; a streamed query is only validated, its `stream_to` may not exist here.
    fn valid(config: &HttpBulkConfig) -> anyhow::Result<()> {
        match config
            .query
            .as_ref()
            .filter(|query| query.stream_to.is_some())
        {
            Some(query) => query::Query::new(query)
                .and(Connection::streaming(config))
                .map(|_| ()),
            None => HttpBulkPublisher::new(config).map(|_| ()),
        }
    }

    /// `llm_agent` is no `http_bulk` configuration: its fields and tool endpoints are checked.
    fn agent(page: &str, config: &Value) {
        serde_json::from_value::<crate::models::LlmAgentConfig>(config.clone())
            .unwrap_or_else(|error| panic!("{page}: {error}"));
    }

    #[test]
    fn the_recipes_in_the_book_are_valid_configurations() {
        let book = concat!(env!("CARGO_MANIFEST_DIR"), "/docs/book/connectors/");
        for (name, recipes) in [
            ("http-bulk.md", 17),
            ("typesense.md", 2),
            ("elasticsearch.md", 2),
            ("postgrest.md", 2),
            ("qdrant.md", 2),
            ("openai.md", 10),
            ("../cookbook/llm.md", 5),
        ] {
            // The book is not part of the published crate.
            let Ok(page) = std::fs::read_to_string(format!("{book}{name}")) else {
                return;
            };
            // A Windows checkout may hold the page with CRLF line ends.
            let page = page.replace("\r\n", "\n");
            let blocks = page.split("```yaml\n").skip(1);
            let mut found = 0;
            for recipe in blocks.filter_map(|rest| rest.split("```").next()) {
                let route: Value = serde_yaml_ng::from_str(recipe).expect("yaml");
                // Either an `input:` or `output:` fragment or a whole named route.
                let route = match route.get("output").or(route.get("input")) {
                    Some(_) => &route,
                    None => route.as_object().unwrap().values().next().unwrap(),
                };
                found += 1;
                // An `input:` fragment is a read recipe; its consumer is built without a server.
                if let Some(input) = route.get("input").and_then(|i| i.get("http_bulk")) {
                    let mut config: HttpBulkConfig = serde_json::from_value(input.clone())
                        .unwrap_or_else(|error| panic!("{name}: {error}"));
                    if let Some(read) = &mut config.read {
                        read.checkpoint_store = None;
                    }
                    tokio::runtime::Builder::new_current_thread()
                        .build()
                        .unwrap()
                        .block_on(HttpBulkConsumer::new(&config, true))
                        .unwrap_or_else(|error| panic!("{name}: {error}"));
                    continue;
                }
                let output = &route["output"];
                let lookups = output["middlewares"].as_array().into_iter().flatten();
                let asked = lookups.map(|middleware| &middleware["lookup"]["from"]);
                let asked = asked.chain([
                    &output["request"]["to"],
                    &output["switch"]["cases"]["delete"],
                ]);
                for (preset, config) in asked.filter_map(named) {
                    if preset == "llm_agent" {
                        agent(name, config);
                        continue;
                    }
                    let config = presets::resolve(preset, config)
                        .unwrap_or_else(|error| panic!("{name}: {error:#}"));
                    valid(&config).unwrap_or_else(|error| panic!("{name}: {error}"));
                }
                let config = match (named(output), output.get("http_bulk")) {
                    (Some(("llm_agent", config)), _) => {
                        agent(name, config);
                        continue;
                    }
                    (Some((preset, config)), _) => presets::resolve(preset, config),
                    (None, Some(config)) => {
                        serde_json::from_value(config.clone()).map_err(Into::into)
                    }
                    (None, None) => continue,
                };
                let config: HttpBulkConfig =
                    config.unwrap_or_else(|error| panic!("{name}: {error:#}"));
                valid(&config).unwrap_or_else(|error| panic!("{name}: {error}"));
            }
            assert_eq!(found, recipes, "{name}");
        }
    }

    #[tokio::test]
    async fn bundled_roots_reject_a_private_ca_that_ca_file_trusts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        #[cfg(feature = "rustls-aws-lc")]
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let generated = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, generated.cert.pem()).unwrap();
        let key =
            rustls::pki_types::PrivateKeyDer::Pkcs8(generated.signing_key.serialize_der().into());
        let provider = crate::endpoints::get_crypto_provider().unwrap();
        let server = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![generated.cert.der().clone()], key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(server));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let Ok(mut tls) = acceptor.accept(socket).await else {
                    continue;
                };
                let mut buffer = [0u8; 4096];
                let _ = tls.read(&mut buffer).await;
                let answer = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";
                let _ = tls.write_all(answer.as_bytes()).await;
                let _ = tls.shutdown().await;
            }
        });
        let get = |tls: crate::models::TlsConfig| {
            let url = url.clone();
            async move {
                let mut config: HttpBulkConfig =
                    serde_json::from_value(serde_json::json!({ "url": url }))?;
                config.tls = tls;
                let connection = Connection::new(&config)?;
                anyhow::Ok(connection.http.get(url).send().await?.text().await?)
            }
        };
        let bundled = crate::models::TlsConfig::new().with_ca_file("$.bundled");
        assert!(get(bundled).await.is_err());
        let trusted = crate::models::TlsConfig::new().with_ca_file(ca.to_string_lossy());
        assert_eq!(get(trusted).await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn a_client_certificate_is_presented_to_the_server() {
        let server = crate::support::tls::MutualTlsServer::start().await;
        let get = |tls: crate::models::TlsConfig| {
            let url = server.url.clone();
            async move {
                let mut config: HttpBulkConfig =
                    serde_json::from_value(serde_json::json!({ "url": url }))?;
                config.tls = tls;
                let connection = Connection::new(&config)?;
                anyhow::Ok(connection.http.get(url).send().await?.text().await?)
            }
        };
        assert!(get(server.anonymous()).await.is_err());
        assert!(get(server.presenting("stranger")).await.is_err());
        assert_eq!(get(server.presenting("client")).await.unwrap(), "ok");

        // `$.bundled` takes the rustls config built here instead of reqwest's own. It can't
        // trust a private server, so only the client certificate is checked.
        let bundled = |tls: crate::models::TlsConfig| {
            get(tls.with_ca_file("$.bundled").with_insecure(true))
        };
        assert!(bundled(server.anonymous()).await.is_err());
        assert_eq!(bundled(server.presenting("client")).await.unwrap(), "ok");
    }
}
