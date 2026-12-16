//! Request plumbing: static assets, query parameters and the Host/Origin checks.

use super::*;

pub(super) trait CanonicalMessageExt {
    fn with_content_type(self, content_type: impl AsRef<str>) -> Self;
    fn with_status_code(self, status_code: impl AsRef<str>) -> Self;
}

impl CanonicalMessageExt for CanonicalMessage {
    fn with_content_type(self, content_type: impl AsRef<str>) -> Self {
        self.with_metadata_kv("Content-Type", content_type)
    }

    fn with_status_code(self, status_code: impl AsRef<str>) -> Self {
        self.with_metadata_kv("http_status_code", status_code)
    }
}

pub(super) fn sanitize_relative_path(request_path: &str) -> Option<PathBuf> {
    let mut sanitized = PathBuf::new();

    for component in Path::new(request_path).components() {
        match component {
            Component::Normal(part) => sanitized.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }

    if sanitized.as_os_str().is_empty() {
        None
    } else {
        Some(sanitized)
    }
}

/// The web UI bundle, embedded into the binary at compile time so a single
/// `cargo install`ed executable can serve the UI without shipping a `static/`
/// directory. In debug builds rust-embed reads the files from disk (live edit);
/// in release builds the bytes are baked into the binary.
#[derive(rust_embed::RustEmbed)]
#[folder = "static/"]
pub(super) struct StaticAssets;

/// Headers on every UI response: no framing by other sites, no MIME sniffing, and a CSP that
/// allows the bundle's own files and its inline scripts by hash.
pub fn ui_security_headers() -> HashMap<String, String> {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    let index = StaticAssets::get("index.html")
        .map(|asset| asset.data)
        .unwrap_or_default();
    let hashes: String = inline_scripts(&String::from_utf8_lossy(&index))
        .map(|script| {
            let digest = Sha256::digest(script.as_bytes());
            format!(
                " 'sha256-{}'",
                base64::engine::general_purpose::STANDARD.encode(digest)
            )
        })
        .collect();
    let csp = format!(
        "default-src 'self'; connect-src 'self' data:; img-src 'self' blob: data:; \
         style-src 'self' 'unsafe-inline'; script-src 'self'{hashes}; \
         object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'"
    );
    HashMap::from([
        ("Content-Security-Policy".to_string(), csp),
        ("X-Frame-Options".to_string(), "DENY".to_string()),
        ("X-Content-Type-Options".to_string(), "nosniff".to_string()),
    ])
}

/// The bodies of the `<script>` elements without `src`, exactly as a CSP hash covers them.
fn inline_scripts(html: &str) -> impl Iterator<Item = &str> {
    html.split("<script").skip(1).filter_map(|rest| {
        let (tag, after) = rest.split_once('>')?;
        let body = after.split_once("</script>")?.0;
        (!tag.contains("src=")).then_some(body)
    })
}

/// Maps an HTTP request path to a key inside the embedded [`StaticAssets`]
/// bundle. Returns `None` for paths that try to escape the asset root.
pub(super) fn embedded_asset_key(request_path: &str) -> Option<String> {
    if request_path == "/" || request_path.is_empty() {
        return Some("index.html".to_string());
    }

    let relative = request_path.trim_start_matches('/');
    // rust-embed keys are always forward-slash separated.
    sanitize_relative_path(relative).map(|path| path.to_string_lossy().replace('\\', "/"))
}

/// Resolves a `/node_modules/...` request to an on-disk path. This only matters
/// for the dev server; production bundles inline their dependencies, so an
/// installed binary never serves from here.
#[cfg(debug_assertions)]
pub(super) fn resolve_node_modules_path(request_path: &str) -> Option<PathBuf> {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let relative = request_path.strip_prefix("/node_modules/")?;
    sanitize_relative_path(relative).map(|path| workspace_root.join("node_modules").join(path))
}

pub(super) fn query_param(msg: &CanonicalMessage, key: &str) -> Option<String> {
    url::form_urlencoded::parse(msg.get_metadata("http_query")?.as_bytes())
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

pub(super) fn consumer_param(msg: &CanonicalMessage) -> Option<String> {
    query_param(msg, "consumer_id").or_else(|| query_param(msg, "consumer"))
}

pub(super) fn request_peer_is_loopback(msg: &CanonicalMessage) -> bool {
    msg.get_metadata("mqb_peer_loopback")
        .is_some_and(|value| value == "true")
}

pub(super) fn header_value<'a>(msg: &'a CanonicalMessage, key: &str) -> Option<&'a str> {
    msg.get_metadata(key)
        .or_else(|| msg.get_metadata(&key.to_ascii_lowercase()))
}

pub(super) fn extract_authority(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    let after_scheme = if let Some((_, remainder)) = trimmed.split_once("://") {
        remainder
    } else {
        trimmed
    };

    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .trim();

    if authority.is_empty() {
        None
    } else {
        Some(authority)
    }
}

/// Extra names a loopback-bound UI answers to, comma-separated (a reverse proxy's).
pub const UI_ALLOWED_HOSTS_ENV: &str = "MQB_UI_ALLOWED_HOSTS";

/// Whether `Host` names this machine. A page that rebinds its DNS name to
/// 127.0.0.1 still sends its own name here, which is what gives it away.
pub(super) fn is_local_host_header(msg: &CanonicalMessage) -> bool {
    let Some(authority) = header_value(msg, "Host").and_then(extract_authority) else {
        return true;
    };
    let host = match authority.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or_default(),
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host),
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
        || std::env::var(UI_ALLOWED_HOSTS_ENV).is_ok_and(|allowed| {
            allowed
                .split(',')
                .any(|name| name.trim().eq_ignore_ascii_case(host))
        })
}

pub(super) fn is_same_origin_request(msg: &CanonicalMessage) -> bool {
    let Some(host) = header_value(msg, "Host").and_then(extract_authority) else {
        return true;
    };

    for header_name in ["Origin", "Referer"] {
        let Some(header) = header_value(msg, header_name) else {
            continue;
        };
        let Some(authority) = extract_authority(header) else {
            return false;
        };
        if !authority.eq_ignore_ascii_case(host) {
            return false;
        }
    }

    true
}

impl UiApp {
    pub(super) fn handle_static_asset(&self, request_path: &str) -> Result<Handled, HandlerError> {
        // Dev server only: serve node_modules from disk. Compiled out of release
        // builds so only debug builds can hit the filesystem here.
        #[cfg(debug_assertions)]
        if request_path.starts_with("/node_modules/") {
            let Some(file_path) = resolve_node_modules_path(request_path) else {
                return Ok(Handled::Publish(msg!("Not Found").with_status_code("404")));
            };
            return match std::fs::read(&file_path) {
                Ok(contents) => Ok(Handled::Publish(msg!(contents).with_content_type(
                    mq_bridge::endpoints::http::guess_content_type(&file_path.to_string_lossy()),
                ))),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    Ok(Handled::Publish(msg!("Not Found").with_status_code("404")))
                }
                Err(err) => Err(HandlerError::NonRetryable(err.into())),
            };
        }

        // Everything else is served from the embedded UI bundle.
        let Some(key) = embedded_asset_key(request_path) else {
            return Ok(Handled::Publish(msg!("Not Found").with_status_code("404")));
        };

        match StaticAssets::get(&key) {
            Some(asset) => Ok(Handled::Publish(
                msg!(asset.data.into_owned())
                    .with_content_type(mq_bridge::endpoints::http::guess_content_type(&key)),
            )),
            None => Ok(Handled::Publish(msg!("Not Found").with_status_code("404"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_csp_allows_exactly_the_inline_scripts_of_the_page() {
        let html = "<script>a()</script><script type=\"module\" src=\"/x.js\"></script><script>\n b()\n</script>";
        assert_eq!(
            inline_scripts(html).collect::<Vec<_>>(),
            ["a()", "\n b()\n"]
        );

        let index = StaticAssets::get("index.html").expect("index.html is embedded");
        let inline = inline_scripts(&String::from_utf8_lossy(&index.data)).count();
        let csp = &ui_security_headers()["Content-Security-Policy"];
        assert!(inline > 0);
        assert_eq!(csp.matches("'sha256-").count(), inline, "{csp}");
        assert!(csp.contains("frame-ancestors 'none'"));
    }
}
