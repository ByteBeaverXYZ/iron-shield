//! Small, bounded favicon lookup for configured public services.

use crate::config::Config;
use axum::{
    extract::{Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::sync::{Mutex, OnceCell, Semaphore};
use url::{Host, Url};

const MAX_ICON_BYTES: usize = 256 * 1024;
const MAX_CACHE_ENTRIES: usize = 128;

#[derive(Clone)]
struct Icon {
    content_type: &'static str,
    bytes: Vec<u8>,
}

/// Per-server icon cache and concurrency limit.
pub struct IconState {
    config: Arc<RwLock<Config>>,
    cache: Mutex<HashMap<String, Arc<OnceCell<Option<Icon>>>>>,
    limit: Semaphore,
}

impl IconState {
    /// Create an icon service for the current configuration.
    pub fn new(config: Arc<RwLock<Config>>) -> Self {
        Self {
            config,
            cache: Mutex::new(HashMap::new()),
            limit: Semaphore::new(4),
        }
    }
}

/// Serve an icon only for a configured service; unknown services return 404.
#[derive(serde::Deserialize)]
pub struct IconQuery {
    site: String,
}

/// Serve a configured service's icon.
pub async fn icon(State(state): State<Arc<IconState>>, Query(query): Query<IconQuery>) -> Response {
    let url = state.config.read().ok().and_then(|config| {
        config
            .sites
            .iter()
            .find(|site| site.name == query.site)
            .map(|site| site.url.clone())
    });
    let Some(url) = url else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(url) = favicon_url(&url) else {
        return fallback_icon();
    };
    let cell = {
        let mut cache = state.cache.lock().await;
        if let Some(cell) = cache.get(url.as_str()) {
            Arc::clone(cell)
        } else if cache.len() < MAX_CACHE_ENTRIES {
            Arc::clone(
                cache
                    .entry(url.to_string())
                    .or_insert_with(|| Arc::new(OnceCell::new())),
            )
        } else {
            return fallback_icon();
        }
    };
    let icon = cell
        .get_or_init(|| async {
            let Ok(_permit) = state.limit.acquire().await else {
                return None;
            };
            fetch_icon(&url).await
        })
        .await;
    match icon {
        Some(icon) => (
            [
                (header::CONTENT_TYPE, icon.content_type),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::CACHE_CONTROL, "private, max-age=3600"),
            ],
            icon.bytes.clone(),
        )
            .into_response(),
        None => fallback_icon(),
    }
}

fn fallback_icon() -> Response {
    (
        [(header::CONTENT_TYPE, "image/svg+xml"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")],
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="gray" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.5"/><path d="M3.5 12h17M12 3.5c2.3 2.3 3.4 5.1 3.4 8.5s-1.1 6.2-3.4 8.5C9.7 18.2 8.6 15.4 8.6 12S9.7 5.8 12 3.5Z"/></svg>"#,
    ).into_response()
}

fn favicon_url(value: &str) -> Option<Url> {
    let mut url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.host(), Some(Host::Domain(_)))
    {
        return None;
    }
    url.set_path("/favicon.ico");
    url.set_query(None);
    url.set_fragment(None);
    Some(url)
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_multicast()
                && !ip.is_unspecified()
                && !ip.is_broadcast()
                && !ip.is_documentation()
                && a != 0
                && a < 224
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 192 && b == 0 && c == 0)
                && !(a == 198 && (b == 18 || b == 19))
        }
        // shortcut: public IPv4 only; add validated IPv6 resolution when needed.
        IpAddr::V6(_) => false,
    }
}

async fn fetch_icon(url: &Url) -> Option<Icon> {
    let host = url.host_str()?;
    let port = url.port_or_known_default()?;
    let addresses: Vec<SocketAddr> = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::lookup_host((host, port)),
    )
    .await
    .ok()?
    .ok()?
    .filter(|address| is_public_ip(address.ip()))
    .collect();
    if addresses.is_empty() {
        return None;
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .resolve_to_addrs(host, &addresses)
        .build()
        .ok()?;
    let mut response = client
        .get(url.clone())
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_ICON_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len().saturating_add(chunk.len()) > MAX_ICON_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let content_type = image_type(&bytes)?;
    Some(Icon {
        content_type,
        bytes,
    })
}

fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0, 0, 1, 0]) {
        Some("image/x-icon")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn configured_private_service_gets_a_fallback_icon() {
        let mut config = Config::default();
        config.sites = vec![
            serde_json::from_str(r#"{"name":"Private","url":"http://127.0.0.1","tags":[]}"#)
                .unwrap(),
        ];
        let state = Arc::new(IconState::new(Arc::new(RwLock::new(config))));
        let response = icon(
            State(state),
            Query(IconQuery {
                site: "Private".into(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/svg+xml");
    }

    #[tokio::test]
    async fn unknown_service_still_returns_not_found() {
        let state = Arc::new(IconState::new(Arc::new(RwLock::new(Config::default()))));
        let response = icon(
            State(state),
            Query(IconQuery {
                site: "missing".into(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn icon_targets_exclude_credentials_private_addresses_and_unsafe_content() {
        assert!(favicon_url("http://user:pass@example.com/").is_none());
        assert!(favicon_url("http://127.0.0.1/").is_none());
        assert!(!is_public_ip("127.0.0.1".parse().unwrap()));
        assert!(!is_public_ip("169.254.169.254".parse().unwrap()));
        assert!(is_public_ip("8.8.8.8".parse().unwrap()));
        assert_eq!(
            favicon_url("https://example.com/a?secret=x")
                .unwrap()
                .as_str(),
            "https://example.com/favicon.ico"
        );
        assert_eq!(image_type(b"<svg onload=alert(1)>"), None);
        assert_eq!(image_type(b"\0\0\x01\0rest"), Some("image/x-icon"));
    }
}
